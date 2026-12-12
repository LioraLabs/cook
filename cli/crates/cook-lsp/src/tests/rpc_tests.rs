use super::*;
use serde_json::json;

#[test]
fn a_written_message_reads_back() {
    let mut buf = Vec::new();
    write(&mut buf, &json!({ "id": 1, "method": "x", "params": { "s": "é" } })).unwrap();
    write(&mut buf, &json!({ "id": 2 })).unwrap();
    let mut input = io::Cursor::new(buf);
    assert_eq!(read(&mut input).unwrap().unwrap()["params"]["s"], "é");
    assert_eq!(read(&mut input).unwrap().unwrap()["id"], 2);
    assert!(read(&mut input).unwrap().is_none());
}

#[test]
fn a_frame_without_content_length_is_an_error() {
    let mut input = io::Cursor::new(b"Content-Type: x\r\n\r\n{}".to_vec());
    assert!(read(&mut input).is_err());
}
