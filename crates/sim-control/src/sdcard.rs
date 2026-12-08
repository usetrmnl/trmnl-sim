//! `/sdcard`: the microSD card in the board's slot (TRMNL Frame), as a card reader sees it.

use super::*;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use sim_api::{SdCardOperation as Op, SdCardReply};

/// Default size of a new card (`POST /sdcard {"inserted": true}`).
const DEFAULT_MB: u64 = 256;

pub fn route(h: &SimHandle, method: &Method, path: &str, q: &[(String, String)], body: &[u8]) -> Result<Reply, String> {
    let file_path = || qget::<String>(q, "path").map(|p| mock::unescape(&p)).ok_or("need ?path=");
    match (method, path) {
        (Method::Get, "/sdcard") => {
            let st = h.status.lock().sd_card;
            let mut v = json!({
                "ok": true, "slot": h.status.lock().board.has_sd_slot, "inserted": st.inserted,
                "bytes": st.bytes, "reads": st.reads, "writes": st.writes,
            });
            if st.inserted {
                match operate(h, Op::List) {
                    Ok(SdCardReply::Files(files)) => {
                        let files: Vec<Value> =
                            files.iter().map(|f| json!({"path": f.path, "size": f.size, "dir": f.dir})).collect();
                        v["files"] = json!(files);
                    }
                    Ok(_) => {}
                    Err(e) => v["files_error"] = json!(e),
                }
            }
            Ok(json_reply(200, v))
        }
        (Method::Post, "/sdcard") => {
            let b = body_json(body)?;
            let inserted = b["inserted"].as_bool().ok_or("need {\"inserted\": bool}")?;
            let bytes = b["size_mb"].as_u64().unwrap_or(DEFAULT_MB) << 20;
            let op = match (inserted, b["image"].as_str(), b["dir"].as_str()) {
                (false, ..) => Op::Eject,
                (true, Some(_), Some(_)) => return Err("give image or dir, not both".into()),
                (true, Some(image), None) => Op::InsertImage(image.into()),
                (true, None, Some(dir)) => Op::InsertDir { dir: dir.into(), bytes },
                (true, None, None) => Op::InsertBlank { bytes },
            };
            done(operate(h, op))
        }
        (Method::Get, "/sdcard/file") => {
            let path = file_path()?;
            Ok(match operate(h, Op::ReadFile(path.clone())) {
                Ok(SdCardReply::Data(data)) => json_reply(
                    200,
                    json!({"ok": true, "path": path, "size": data.len(), "data_base64": B64.encode(&data)}),
                ),
                Ok(_) => err(500, "unexpected reply"),
                Err(e) => err(409, e),
            })
        }
        (Method::Put, "/sdcard/file") => done(operate(h, Op::WriteFile(file_path()?, body.to_vec()))),
        (Method::Delete, "/sdcard/file") => done(operate(h, Op::Remove(file_path()?))),
        (Method::Post, "/sdcard/export") => {
            let path = body_json(body)?["path"].as_str().ok_or("need {\"path\": string}")?.to_string();
            done(operate(h, Op::Export(path.into())))
        }
        _ => Ok(err(404, "no such route")),
    }
}

fn operate(h: &SimHandle, operation: Op) -> Result<SdCardReply, String> {
    let (reply, rx) = crossbeam_channel::bounded(1);
    h.send(Command::SdCard { operation, reply });
    // Loading or exporting a card image of several GB takes a while.
    rx.recv_timeout(Duration::from_secs(300)).map_err(|_| "no answer from the emulator".to_string())?
}

fn done(r: Result<SdCardReply, String>) -> Result<Reply, String> {
    Ok(match r {
        Ok(_) => json_reply(200, json!({ "ok": true })),
        Err(e) => err(409, e),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sim_api::Frame;

    #[test]
    fn file_paths_are_unescaped_and_replies_carry_base64() {
        let (h, p) = sim_api::channel(std::sync::Arc::new(Frame::new(1, 1).into()));
        let worker = std::thread::spawn(move || {
            let Command::SdCard { operation: Op::ReadFile(path), reply } = p.commands.recv().unwrap() else {
                panic!("read")
            };
            assert_eq!(path, "/my images/a.png");
            reply.send(Ok(SdCardReply::Data(b"png".to_vec()))).unwrap();
            let Command::SdCard { operation: Op::InsertBlank { bytes }, reply } = p.commands.recv().unwrap() else {
                panic!("insert")
            };
            assert_eq!(bytes, 64 << 20);
            reply.send(Err("no slot".into())).unwrap();
        });
        let q = vec![("path".to_string(), "%2Fmy%20images%2Fa.png".to_string())];
        let r = super::super::route(&h, &Method::Get, "/sdcard/file", &q, b"").unwrap();
        let v: Value = serde_json::from_reader(r.into_reader()).unwrap();
        assert_eq!(v["data_base64"], "cG5n");
        let r = super::super::route(&h, &Method::Post, "/sdcard", &[], br#"{"inserted":true,"size_mb":64}"#).unwrap();
        assert_eq!(r.status_code().0, 409);
        worker.join().unwrap();
    }
}
