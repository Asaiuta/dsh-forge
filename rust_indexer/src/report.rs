//! Session-scoped Markdown from the immutable ledger. No live workspace reads.
//! Do not attribute edits across a break in the recorded hash chain.
use crate::budget::V2Error;
use crate::govern::iso_ms;
use crate::ledger::{self, LedgerNode, StorePaths};
use serde_json::{json,Value};
use std::collections::{BTreeMap, VecDeque};

const MAX_BATCHES: usize = 100;
const MAX_NODES: usize = 256;
const MAX_SOURCE: u64 = 32 * 1024 * 1024;
const MAX_SIDE: u64 = 2 * 1024 * 1024;

/// Untrusted ledger metadata stays on a single line outside Markdown links/HTML.
pub(crate) fn plain(value:&str) -> String {
    let mut out=String::new();
    for c in value.chars() {
        if out.len()>=512 { out.push('…'); break; }
        match c {
            '<'=>out.push_str("&lt;"), '>'=>out.push_str("&gt;"), '&'=>out.push_str("&amp;"),
            '\\'|'['|']'|'*'|'_'|'|'|'~'|'\u{60}'=>{out.push('\\');out.push(c);}
            c if c.is_control()=>out.push(' '),
            _=>out.push(c),
        }
    }
    out
}

struct Document {
    body:String,
    limit:usize,
    clipped:bool,
    skipped:usize,
    remaining:u64,
}

impl Document {
    fn push(&mut self, line:&str) {
        if self.clipped { return; }
        if self.body.len()+line.len()+1>self.limit.saturating_sub(256) { self.clipped=true; return; }
        self.body.push_str(line);
        self.body.push('\n');
    }

    fn side(&mut self, store:&StorePaths, id:Option<&str>) -> Result<String,&'static str> {
        let Some(id)=id else { return Ok(String::new()); };
        if self.remaining==0 { return Err("reportByteLimit"); }
        let max=self.remaining.min(MAX_SIDE);
        let bytes=ledger::get_blob_limited(store,id,max).inspect_err(|_|self.remaining-=max)?;
        self.remaining-=bytes.len() as u64;
        if bytes.contains(&0) {return Err("binary");}
        String::from_utf8(bytes).map_err(|_|"invalidUtf8")
    }

    fn pair(&mut self,store:&StorePaths,first:&LedgerNode,last:&LedgerNode) -> Result<(String,String),&'static str> {
        Ok((self.side(store,first.before.as_deref())?, self.side(store,last.after.as_deref())?))
    }

    fn net(&mut self,store:&StorePaths,changes:&[&LedgerNode],patch:bool) -> Result<(),&'static str> {
        if changes.windows(2).any(|p|p[0].after!=p[1].before) { return Err("snapshotChainGap"); }
        let (before,after)=self.pair(store,changes[0],changes.last().unwrap())?;
        if before==after { self.push("净变化 +0 / -0");return Ok(()); }
        let a=before.lines().take(50_001).count();
        let b=after.lines().take(50_001).count();
        if a+b>50_000 || a.saturating_mul(b)>4_000_000 {return Err("lineDiffLimit");}
        let (hunks,coarse)=crate::edit_v2::diff_hunks(before.strip_suffix('\n').unwrap_or(&before), after.strip_suffix('\n').unwrap_or(&after));
        if coarse {return Err("lineDiffLimit");}
        let count=|kind:&str|hunks.iter().flat_map(|h|h.lines.iter()).filter(|l|l["kind"]==kind).count();
        self.push(&format!("净变化 +{} / -{}",count("+"),count("-")));
        if patch {
            self.push("");
            for hunk in hunks {
                self.push(&format!("    {}",hunk.header));
                for line in hunk.lines {
                    if self.clipped {break;}
                    let text=line["text"].as_str().unwrap_or("").replace('\r',"\\r");
                    self.push(&format!("    {}{text}",line["kind"].as_str().unwrap_or(" ")));
                }
            }
            self.push("");
        }
        Ok(())
    }

    fn symbols(&mut self,store:&StorePaths,node:&LedgerNode) -> Result<(),&'static str> {
        if crate::lang::detect_lang(&node.file).is_none()
            && crate::geo::detect_geo_lang(&node.file).is_none()
        {
            return Err("unsupportedLanguage");
        }
        let (before,after)=self.pair(store,node,node)?;
        let changes=crate::diff_symbols::compare(&node.file,&before,&after)?;
        if changes.total>changes.rows.len() {
            self.skipped+=1;
            self.push(&format!("  - 显示 {} / {} 个符号",changes.rows.len(),changes.total));
        }
        for row in changes.rows {
            self.push(&format!("  - {} {} {}{}",row["change"].as_str().unwrap_or(""),row["kind"].as_str().unwrap_or(""),
                plain(row["qualifiedName"].as_str().unwrap_or("")), if row["ambiguousIdentity"]==true {"（同名候选）"} else {""}));
        }
        Ok(())
    }
}

pub fn render(req:&Value,store:&StorePaths,session:&str,heading:&str,limit:usize)->Result<(Value,String),V2Error>{
    let number=|key:&str,default:u64|->Result<u64,V2Error>{
        match req.get(key) {
            None=>Ok(default),
            Some(id)=>id.as_u64().filter(|id|*id>0).ok_or_else(||V2Error::eparam(format!("invalid {key}"),"pass a positive batch ID")),
        }
    };
    let start=number("fromBatch",1)?;
    let end=number("toBatch",u64::MAX)?;
    if start>end {return Err(V2Error::eparam("reversed report range","fromBatch must not exceed toBatch"));}
    let mut selected=VecDeque::new();
    let mut matched=0;
    let mut nodes=0;
    ledger::visit_batches(store, |batch|{
        if !(start..=end).contains(&batch.id) || !ledger::visible(&batch, session) { return; }
        matched+=1;
        nodes+=batch.nodes.len();
        selected.push_back(batch);
        while selected.len()>1 && (selected.len()>MAX_BATCHES || nodes>MAX_NODES) {
            nodes-=selected.pop_front().unwrap().nodes.len();
        }
    })?;
    let batch_truncated = selected.len() < matched;
    let nodes_truncated = nodes > MAX_NODES;
    let truncated = batch_truncated || nodes_truncated;
    let mut doc=Document{body:String::new(),limit,clipped:false,skipped:0,remaining:MAX_SOURCE};
    doc.push("# Forge 会话变更报告\n");
    doc.push(&format!("工作区 {}  \n会话 {}  \n覆盖 {} / {matched} 批，共 {nodes} 次文件改动\n", plain(&store.root),plain(session),selected.len()));
    if let (Some(first),Some(last))=(selected.front(),selected.back()) {
        doc.push(&format!("批次 b{} 至 b{}，UTC {} 至 {}\n",first.id,last.id,iso_ms(first.ts),iso_ms(last.ts)));
    }
    if batch_truncated { doc.push("> 批次或文件数超过上限，仅显示最近可容纳的完整批次。可缩小批次范围再导出。\n"); }
    if nodes_truncated {
        doc.push(&format!("> 单批文件改动数超过上限，仅展示前 {MAX_NODES} / {nodes} 次文件改动。\n"));
    }
    if !heading.is_empty() {doc.push(heading);}
    fn batch_nodes(batch: &ledger::LedgerBatch, truncate: bool) -> &[LedgerNode] {
        if truncate {
            &batch.nodes[..batch.nodes.len().min(MAX_NODES)]
        } else {
            &batch.nodes
        }
    }
    let mut files:BTreeMap<&str,Vec<&LedgerNode>>=BTreeMap::new();
    for batch in &selected {
        for node in batch_nodes(batch, nodes_truncated) {files.entry(&node.file).or_default().push(node);}
    }
    doc.push("## 文件汇总\n");
    for (path,changes) in &files {
        if doc.clipped {break;}
        doc.push(&format!("### {} · {} 次\n",plain(path),changes.len()));
        if let Err(why)=doc.net(store,changes,req["includePatch"]==true) {
            doc.skipped+=1;
            doc.push(&format!("未计算净变化（{why}）"));
        }
        doc.push("");
    }
    doc.push("## 批次记录\n");
    for batch in &selected {
        if doc.clipped {break;}
        let origin=batch.dsh.as_ref().unwrap();
        doc.push(&format!("### b{} · {} UTC · {}\n",batch.id,iso_ms(batch.ts),plain(&batch.kind)));
        doc.push(&format!("{}（{}）{}{}{}  \n变更原因 {}\n",plain(&origin.agent_name),plain(&batch.actor),
            origin.parent_agent_name.as_ref().map(|s|format!(" · 父代理 {}",plain(s))).unwrap_or_default(),
            origin.team_id.as_ref().map(|s|format!(" · Team {}",plain(s))).unwrap_or_default(),
            origin.task.as_ref().map(|t|format!(" · 任务 {} {}",plain(&t.id),plain(&t.subject))).unwrap_or_default(),
            plain(&batch.reason)));
        for node in batch_nodes(batch, nodes_truncated) {
            if doc.clipped {break;}
            doc.push(&format!("- {} {}",plain(&node.op),plain(&node.file)));
            if let Err(why)=doc.symbols(store,node) {
                doc.skipped+=1;
                doc.push(&format!("  - 跳过符号分析（{why}）"));
            }
        }
        if nodes_truncated && batch.nodes.len() > MAX_NODES {
            doc.push(&format!("- ……其余 {} 次文件改动已省略", batch.nodes.len() - MAX_NODES));
        }
        doc.push("");
    }
    if doc.clipped { doc.body.push_str("\n> 报告已达到输出上限。请缩小批次范围或省略补丁。\n"); }
    Ok((json!({"format":"markdown","batches":selected.len(),"matched":matched,"files":files.len(),"skipped":doc.skipped,
        "truncated":truncated||doc.clipped,"complete":!(truncated||doc.clipped)&&doc.skipped==0}),doc.body))
}

pub fn export(req:&Value,root:&str)->Result<(Value,String),V2Error>{
    let session=req.get("rootSessionId").and_then(Value::as_str).filter(|s|!s.trim().is_empty())
        .ok_or_else(||V2Error::eparam("session scope required","use the current DSH session"))?;
    let store=ledger::store_for(root);
    let title=crate::project::report_heading(&store,session)?;
    render(req,&store,session,&title,192*1024)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{DshLedgerOrigin, LedgerNode};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    struct TempStore {
        base: PathBuf,
        store: StorePaths,
    }

    impl TempStore {
        fn new(tag: &str) -> Self {
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let base = std::env::temp_dir().join(format!(
                "dsh-report-test-{tag}-{}-{seq}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&base);
            let store = ledger::store_for_in(&base, "/ws");
            Self { base, store }
        }
    }

    impl Drop for TempStore {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    fn test_origin(session: &str) -> DshLedgerOrigin {
        DshLedgerOrigin {
            session_id: session.to_string(),
            agent_id: "agent-1".to_string(),
            agent_name: "tester".to_string(),
            root_session_id: Some(session.to_string()),
            parent_agent_name: None,
            team_id: None,
            task: None,
        }
    }

    #[test]
    fn single_batch_exceeding_max_nodes_is_preserved_and_truncated_gracefully() {
        let tmp = TempStore::new("oversized-batch");
        let before = ledger::put_blob(&tmp.store, b"fn a() {}\n").unwrap();
        let after = ledger::put_blob(&tmp.store, b"fn a() { let _ = 1; }\n").unwrap();
        let total_nodes = MAX_NODES + 10;
        let nodes: Vec<LedgerNode> = (0..total_nodes)
            .map(|i| LedgerNode {
                file: format!("src/file{i:03}.rs"),
                op: "update".to_string(),
                before: Some(before.clone()),
                after: Some(after.clone()),
                bytes: 22,
                eol: "\n".to_string(),
                bom: false,
            })
            .collect();
        let origin = test_origin("sess-big");
        ledger::append_batch(&tmp.store, "edit", "bulk change", "agent", None, Some(&origin), nodes)
            .unwrap();

        let (summary, body) =
            render(&json!({}), &tmp.store, "sess-big", "", 192 * 1024).unwrap();
        assert_eq!(summary["batches"], 1);
        assert_eq!(summary["matched"], 1);
        assert_eq!(summary["files"], MAX_NODES);
        assert_eq!(summary["truncated"], true);
        assert_eq!(summary["complete"], false);
        assert!(body.contains(&format!("覆盖 1 / 1 批，共 {total_nodes} 次文件改动")), "{body}");
        assert!(body.contains("### b1"), "{body}");
        assert!(body.contains(&format!("仅展示前 {MAX_NODES} / {total_nodes}")), "{body}");
    }

    #[test]
    fn geo_supported_language_runs_symbol_diff_in_report() {
        let tmp = TempStore::new("geo-lang");
        let before = ledger::put_blob(&tmp.store, b"#!/usr/bin/env bash\n").unwrap();
        let after = ledger::put_blob(
            &tmp.store,
            b"#!/usr/bin/env bash\ndeployProd() {\n  echo ok\n}\n",
        )
        .unwrap();
        let origin = test_origin("sess-geo");
        ledger::append_batch(
            &tmp.store,
            "edit",
            "add shell function",
            "agent",
            None,
            Some(&origin),
            vec![LedgerNode {
                file: "scripts/deploy.sh".to_string(),
                op: "update".to_string(),
                before: Some(before),
                after: Some(after),
                bytes: 49,
                eol: "\n".to_string(),
                bom: false,
            }],
        )
        .unwrap();

        let (summary, body) =
            render(&json!({}), &tmp.store, "sess-geo", "", 192 * 1024).unwrap();
        assert_eq!(summary["skipped"], 0, "body={body}");
        assert_eq!(summary["complete"], true, "body={body}");
        assert!(!body.contains("unsupportedLanguage"), "{body}");
        assert!(body.contains("added function deployProd"), "{body}");
    }
}
