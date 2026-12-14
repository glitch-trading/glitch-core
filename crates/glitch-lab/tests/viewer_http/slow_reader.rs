#![allow(clippy::unwrap_used)]

use std::{
    fs,
    io::{BufRead, BufReader},
};

use super::*;
use glitch_store::Registry;

#[test]
fn large_asset_reaches_slow_reader_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("registry.db");
    drop(Registry::open_rw(&db).unwrap());
    let web = dir.path().join("dist");
    fs::create_dir_all(web.join("assets")).unwrap();
    fs::write(web.join("index.html"), "<main>Lab</main>").unwrap();
    let asset = b"/* Lab asset */\n".repeat(327_680);
    fs::write(web.join("assets/lab.js"), &asset).unwrap();
    let mut viewer = Viewer::open(&db, None, None).unwrap();
    viewer.enable_web(&web).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let mut client = TcpStream::connect(addr).unwrap();
    client.set_read_timeout(Some(TIMEOUT)).unwrap();
    write!(
        client,
        "GET /assets/lab.js HTTP/1.1\r\nHost: {addr}\r\n\r\n"
    )
    .unwrap();
    let (stream, _) = listener.accept().unwrap();
    stream.set_nonblocking(true).unwrap();

    let result = thread::scope(|scope| {
        let handler = scope.spawn(|| handle(&viewer, stream, &addr.to_string(), None));
        let mut reader = BufReader::new(client);
        let mut status = String::new();
        reader.read_line(&mut status).unwrap();
        assert_eq!(status, "HTTP/1.1 200 OK\r\n");

        let mut header = String::new();
        let mut content_length = None;
        while reader.read_line(&mut header).unwrap() != 0 && header != "\r\n" {
            if let Some(value) = header.strip_prefix("Content-Length: ") {
                content_length = Some(value.trim().parse::<usize>().unwrap());
            }
            header.clear();
        }

        thread::sleep(Duration::from_millis(200));
        let mut body = Vec::new();
        reader.read_to_end(&mut body).unwrap();
        (handler.join().unwrap(), content_length, body)
    });
    let (handled, content_length, body) = result;
    assert_eq!(content_length, Some(asset.len()));
    assert_eq!(body.len(), asset.len(), "handler result: {handled:?}");
    assert!(body == asset);
    handled.unwrap();
}
