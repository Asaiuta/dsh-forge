//! One FIFO owns the only cursor directory and all semantic snapshots. The other
//! runs proven cursor-free reads. A barrier stops admission until its reply is out.
use crate::{budget::V2Error, dsl::QueryStep, metrics, query, v2::CursorStore};
use serde_json::Value;
use std::sync::mpsc::{self, SyncSender};
use std::time::{Duration, Instant};

const DEPTH: usize = 16;
const MAX_QUEUED_FRAME: usize = 64 * 1024;

#[derive(Debug, PartialEq, Eq)]
enum Route {
    Light,
    Primary,
    Barrier,
}

pub(crate) struct Job {
    req: Value,
    parsed: Option<Result<Vec<QueryStep>, V2Error>>,
    prepare: Duration,
    route: Route,
}

impl Job {
    fn parse(line: &str) -> Self {
        let req: Value = match serde_json::from_str(line) {
            Ok(req) => req,
            Err(err) => {
                return Self {
                    req: Value::Null,
                    parsed: Some(Err(V2Error::eparam(
                        format!("invalid JSON request: {err}"),
                        "send one valid JSON object per line",
                    ))),
                    prepare: Duration::ZERO,
                    route: Route::Barrier,
                };
            }
        };
        let started = (req["metrics"] == true).then(Instant::now);
        let mut parsed = None;
        // Untagged clients cannot demultiplex replies. Oversized requests run
        // alone to bound queued memory without imposing a new input limit.
        let route = if !req["id"].is_u64() || line.len() > MAX_QUEUED_FRAME {
            Route::Barrier
        } else {
            match req["method"].as_str() {
                Some("query") => {
                    let result = query::parse(&req);
                    let light = result.as_ref().is_ok_and(|steps| query::is_light(steps));
                    parsed = Some(result);
                    if light {
                        Route::Light
                    } else {
                        Route::Primary
                    }
                }
                Some("guard") if req["checks"].as_array().is_some_and(|rows| rows.len() == 1) => {
                    Route::Light
                }
                Some("search" | "symbols" | "read" | "guard") => Route::Primary,
                // All writes, planning, recovery, forget/reset and unknown RPCs.
                _ => Route::Barrier,
            }
        };
        Self {
            req,
            parsed,
            route,
            prepare: started.map_or(Duration::ZERO, |s| s.elapsed()),
        }
    }

    pub(crate) fn execute(self, cursors: Option<&mut CursorStore>) -> Value {
        metrics::measure(&self.req, self.prepare, || {
            let req = &self.req;
            let id = &req["id"];
            let result = match self.parsed {
                Some(Ok(steps)) => query::run_parsed(req, &steps, cursors.as_deref()),
                Some(Err(error)) => Err(error),
                None if req["method"] == "guard" => crate::ledger::with_consistent_read(
                    &crate::ledger::store_for(&crate::root_of(req)),
                    || crate::guard::guard_method(req),
                ),
                None => match CursorStore::require(cursors) {
                    Ok(store) => return crate::dispatch(req, store),
                    Err(error) => Err(error),
                },
            };
            crate::reply(id, result)
        })
    }
}

enum Message {
    Run(Job),
    Fence(mpsc::Sender<()>),
}

fn worker(
    rx: mpsc::Receiver<Message>,
    mut store: Option<CursorStore>,
    serve: impl Fn(Job, Option<&mut CursorStore>),
) {
    for message in rx {
        match message {
            Message::Run(job) => serve(job, store.as_mut()),
            Message::Fence(done) => {
                let _ = done.send(());
            }
        }
    }
}

fn drain(tx: &SyncSender<Message>) -> Result<(), ()> {
    let (done, wait) = mpsc::channel();
    tx.send(Message::Fence(done)).map_err(|_| ())?;
    wait.recv().map_err(|_| ())
}

/// Backpressure blocks the reader, never drops or resubmits a frame. On EOF
/// sender drop closes both queues; scoped joins finish all admitted requests.
pub(crate) fn run(
    lines: impl Iterator<Item = String>,
    serve: impl Fn(Job, Option<&mut CursorStore>) + Sync,
) -> Result<(), ()> {
    std::thread::scope(|scope| {
        let (primary, rx) = mpsc::sync_channel(DEPTH);
        let (light, fast_rx) = mpsc::sync_channel(DEPTH);
        let serve = &serve;
        std::thread::Builder::new()
            .name("forge-primary".into())
            .stack_size(8 * 1024 * 1024)
            .spawn_scoped(scope, move || {
                worker(rx, Some(CursorStore::default()), serve)
            })
            .map_err(|_| ())?;
        std::thread::Builder::new()
            .name("forge-light".into())
            .stack_size(8 * 1024 * 1024)
            .spawn_scoped(scope, move || worker(fast_rx, None, serve))
            .map_err(|_| ())?;
        let mut light_pending = false;
        for line in lines {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let job = Job::parse(line);
            match job.route {
                Route::Light => {
                    light.send(Message::Run(job)).map_err(|_| ())?;
                    light_pending = true;
                }
                Route::Primary => primary.send(Message::Run(job)).map_err(|_| ())?,
                Route::Barrier => {
                    if light_pending {
                        drain(&light)?;
                        light_pending = false;
                    }
                    // Prior primary reads precede this request by FIFO. Do not
                    // admit any later light read until the barrier has finished.
                    primary.send(Message::Run(job)).map_err(|_| ())?;
                    drain(&primary)?;
                }
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    #[test]
    fn only_identified_bounded_reads_can_cross_the_primary_fifo() {
        for method in [
            "edit",
            "fileops",
            "opsPlan",
            "opsCommit",
            "recoveryTargets",
            "rollback",
            "resetCache",
            "forgetRevisions",
            "project",
            "ping",
            "newMethod",
        ] {
            let req = json!({"id":1,"method":method,"dsl":"read('a')","dryRun":true});
            assert_eq!(
                Job::parse(&req.to_string()).route,
                Route::Barrier,
                "{method}"
            );
        }
        let mut req = json!({"method":"query","q":"stat('a')"});
        assert_eq!(Job::parse(&req.to_string()).route, Route::Barrier);
        req["id"] = json!(2);
        assert_eq!(Job::parse(&req.to_string()).route, Route::Light);
        req["dsl"] = json!("read(files=['a'])");
        assert_eq!(Job::parse(&req.to_string()).route, Route::Primary);
        req["dsl"] = json!("read('a')");
        req["extra"] = json!("x".repeat(MAX_QUEUED_FRAME));
        assert_eq!(Job::parse(&req.to_string()).route, Route::Barrier);
    }

    #[test]
    fn overlap_preserves_cache_ownership_and_barrier_order() {
        // Hold the primary job open until a complete light read + guard passes it.
        // Rendezvous rather than latency thresholds make serial dispatch fail deterministically.
        let frames = [
            json!({"id":1,"method":"query","dsl":"refs('a')"}),
            json!({"id":2,"method":"query","dsl":"read('a:1')"}),
            json!({"id":3,"method":"guard","checks":[{}]}),
            json!({"id":4,"method":"edit"}),
            json!({"id":5,"method":"query","dsl":"stat('a')"}),
        ];
        let (started, start) = mpsc::channel();
        let (finished, finish) = mpsc::channel();
        let (start, finish) = (Mutex::new(start), Mutex::new(finish));
        let order = Mutex::new(Vec::new());
        let wait = Duration::from_secs(5);
        run(frames.iter().map(Value::to_string), |job, store| {
            let id = job.req["id"].as_u64().unwrap();
            assert_eq!(store.is_some(), matches!(id, 1 | 4));
            let response = metrics::measure(&json!({"metrics":true}), Duration::ZERO, || {
                match id {
                    1 => {
                        metrics::source(true);
                        started.send(()).unwrap();
                        finish.lock().unwrap().recv_timeout(wait).unwrap();
                        metrics::semantic(true, true);
                    }
                    2 => {
                        start.lock().unwrap().recv_timeout(wait).unwrap();
                        metrics::source(false);
                        metrics::semantic(false, false);
                    }
                    _ => {}
                }
                json!({})
            });
            assert!(metrics::current().is_none());
            let m = &response["metrics"];
            let (hit, miss) = (u64::from(id == 1), u64::from(id == 2));
            assert_eq!(m["sourceCache"], json!({"hits":hit,"misses":miss}));
            assert_eq!(
                m["semanticCache"],
                json!({"hits":hit,"diskHits":hit,"misses":miss})
            );
            order.lock().unwrap().push(id);
            if id == 3 {
                finished.send(()).unwrap();
            }
        })
        .unwrap();
        assert_eq!(order.into_inner().unwrap(), [2, 3, 1, 4, 5]);
    }

    #[test]
    fn queued_light_reads_drain_before_a_barrier_and_at_eof() {
        let count = 3 * DEPTH;
        let lines = (0..=count * 2).map(|id| {
            let method = if id == count {
                "forgetRevisions"
            } else {
                "query"
            };
            json!({"id":id,"method":method,"dsl":"stat('a')"}).to_string()
        });
        let seen = Mutex::new(Vec::new());
        run(lines, |job, _| {
            seen.lock().unwrap().push(job.req["id"].as_u64().unwrap())
        })
        .unwrap();
        assert_eq!(
            seen.into_inner().unwrap(),
            (0..=2 * count as u64).collect::<Vec<_>>()
        );
    }
}
