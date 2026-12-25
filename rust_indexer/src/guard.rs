//! CAS guard (protocol v2 `guard` method): a path + sha256 checklist shared by
//! read receipts, edit requests and rollback. One miss fails the whole check —
//! the caller asked "are all of these still the bytes I saw".

use crate::budget::V2Error;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// Lowercase hex sha256 of `bytes` — the `revision` format on every v2 receipt.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex_digest(hasher)
}

fn hex_digest(hasher: Sha256) -> String {
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// One requested check. `expected` is the sha256 the caller observed.
pub struct GuardCheck {
    pub path: String,
    pub expected: String,
}

pub struct GuardOutcome {
    pub ok: bool,
    pub mismatches: Vec<Value>,
}

/// Verify every check against the current disk bytes. A file that no longer
/// exists is a mismatch with `actual: null`, not an error: the caller needs the
/// news to re-read, and an error envelope would hide which paths moved.
pub fn check_all(checks: &[GuardCheck]) -> Result<GuardOutcome, V2Error> {
    let mut mismatches = Vec::new();
    for check in checks {
        let actual = match std::fs::metadata(&check.path) {
            Ok(meta) if meta.is_file() => match std::fs::File::open(&check.path).and_then(|mut file| {
                let mut hasher = Sha256::new();
                std::io::copy(&mut file, &mut hasher)?;
                Ok(hex_digest(hasher))
            }) {
                Ok(digest) => Some(digest),
                Err(e) => {
                    return Err(V2Error::eio(
                        format!("cannot read {}: {e}", check.path),
                        "check the file is readable, then re-run the guard",
                    ))
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(V2Error::eio(
                format!("cannot stat {}: {e}", check.path),
                "check the file is accessible and retry",
            )),
            Ok(_) => return Err(V2Error::eparam(
                format!("not a file: {}", check.path),
                "check a regular file or an absent path",
            )),
        };
        let matches = if check.expected == "absent" {
            actual.is_none()
        } else {
            actual.as_deref() == Some(check.expected.as_str())
        };
        if !matches {
            mismatches.push(json!({
                "path": check.path,
                "expected": check.expected,
                "actual": actual,
            }));
        }
    }
    Ok(GuardOutcome {
        ok: mismatches.is_empty(),
        mismatches,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_file(name: &str, body: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("dsh-guard-{}-{name}", std::process::id()));
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn guard_passes_when_every_hash_matches() {
        let file = temp_file("ok.txt", b"hello");
        let sha = sha256_hex(b"hello");
        let out = check_all(&[GuardCheck {
            path: file.to_string_lossy().into(),
            expected: sha,
        }])
        .unwrap();
        assert!(out.ok);
        assert!(out.mismatches.is_empty());
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn guard_reports_mismatch_and_missing_file() {
        let file = temp_file("moved.txt", b"changed");
        let sha = sha256_hex(b"hello");
        let missing =
            std::env::temp_dir().join(format!("dsh-guard-{}-gone.txt", std::process::id()));
        let out = check_all(&[
            GuardCheck {
                path: file.to_string_lossy().into(),
                expected: sha.clone(),
            },
            GuardCheck {
                path: missing.to_string_lossy().into(),
                expected: sha,
            },
        ])
        .unwrap();
        assert!(!out.ok);
        assert_eq!(out.mismatches.len(), 2);
        assert_eq!(out.mismatches[0]["actual"], json!(sha256_hex(b"changed")));
        assert_eq!(out.mismatches[1]["actual"], json!(null));
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn sha256_hex_matches_the_known_digest() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        );
    }
}

// ---------------------------------------------------------------------------
// Protocol entry point
// ---------------------------------------------------------------------------

/// Protocol v2 `guard`: verify a path+sha256 checklist in one call.
pub fn guard_method(req: &Value) -> Result<(Value, String), V2Error> {
    let checks: Vec<GuardCheck> = req
        .get("checks")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .map(|row| {
                    Ok(GuardCheck {
                        path: row["path"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                V2Error::eparam(
                                    "each check needs a path",
                                    "checks:[{path, sha256}]",
                                )
                            })?
                            .to_string(),
                        expected: row["sha256"]
                            .as_str()
                            .filter(|s| *s == "absent" || crate::revisions::is_sha256(s))
                            .ok_or_else(|| {
                                V2Error::eparam(
                                    "each check needs a 64-hex sha256 or absent",
                                    "copy the revision from a forge_query read receipt",
                                )
                            })?
                            .to_lowercase(),
                    })
                })
                .collect::<Result<Vec<_>, V2Error>>()
        })
        .transpose()?
        .ok_or_else(|| V2Error::eparam("checks is required", "checks:[{path, sha256}]"))?;
    let outcome = check_all(&checks)?;
    let mut lines = vec![if outcome.ok {
        "guard ok: every path still holds the expected bytes".to_string()
    } else {
        format!(
            "guard mismatch: {} of {} path(s) changed",
            outcome.mismatches.len(),
            checks.len()
        )
    }];
    for mismatch in &outcome.mismatches {
        lines.push(format!(
            "  {} expected {} actual {}",
            mismatch["path"].as_str().unwrap_or(""),
            mismatch["expected"].as_str().unwrap_or(""),
            mismatch["actual"].as_str().unwrap_or("absent"),
        ));
    }
    let value = json!({ "ok": outcome.ok, "mismatches": outcome.mismatches });
    Ok((value, lines.join("\n")))
}
