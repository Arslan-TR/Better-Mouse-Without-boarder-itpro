use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tokio::time::timeout;

use crate::receive::{handle, ShareEvent};
use crate::send::{write_files, write_text, Outgoing, Sender};
use crate::server::ShareServer;
use crate::tls::{Authorize, Identity};
use crate::wire::*;

fn identity() -> Identity {
    let ck = rcgen::generate_simple_self_signed(vec!["ignored".to_string()]).unwrap();
    let pem = format!("{}\n{}", ck.cert.pem(), ck.key_pair.serialize_pem());
    Identity::from_pem(&pem).unwrap()
}

#[test]
fn reads_the_pem_lan_mouse_writes() {
    let ck = rcgen::generate_simple_self_signed(vec!["ignored".to_string()]).unwrap();
    let key = ck.key_pair.serialize_pem().replace("PRIVATE KEY-----", "PRIVATE_KEY-----");
    let id = Identity::from_pem(&format!("{key}\n{}", ck.cert.pem())).unwrap();
    assert_eq!(id.fingerprint(), crate::tls::fingerprint(ck.cert.der()));
}

fn allow(list: &[&Identity]) -> Authorize {
    let fps: Vec<String> = list.iter().map(|i| i.fingerprint()).collect();
    Arc::new(move |fp: &str| fps.iter().any(|f| f == fp))
}

async fn start(
    server: &Identity,
    allowed: &[&Identity],
    dir: PathBuf,
) -> (ShareServer, SocketAddr, UnboundedReceiver<ShareEvent>) {
    let (tx, rx) = unbounded_channel();
    let s = ShareServer::bind("127.0.0.1:0".parse().unwrap(), server, allow(allowed), dir, tx)
        .await
        .unwrap();
    let addr = s.local_addr;
    (s, addr, rx)
}

async fn next(rx: &mut UnboundedReceiver<ShareEvent>) -> ShareEvent {
    timeout(Duration::from_secs(10), rx.recv()).await.expect("timeout").expect("closed")
}

#[tokio::test]
async fn text_roundtrip_between_authorized_peers() {
    let (a, b) = (identity(), identity());
    let dir = tempfile::tempdir().unwrap();
    let (_srv, addr, mut rx) = start(&b, &[&a], dir.path().into()).await;
    let sender = Sender::new(&a, allow(&[&b])).unwrap();
    sender.send_text(addr, Some(&b.fingerprint()), "merhaba dünya ğüşiöç 🙂").await.unwrap();
    match next(&mut rx).await {
        ShareEvent::Text { from, text } => {
            assert_eq!(text, "merhaba dünya ğüşiöç 🙂");
            assert_eq!(from, a.fingerprint());
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn image_roundtrip() {
    let (a, b) = (identity(), identity());
    let dir = tempfile::tempdir().unwrap();
    let (_srv, addr, mut rx) = start(&b, &[&a], dir.path().into()).await;
    let sender = Sender::new(&a, allow(&[&b])).unwrap();
    let rgba: Vec<u8> = (0..(4 * 3 * 4)).map(|i| i as u8).collect();
    sender.send_image(addr, Some(&b.fingerprint()), 4, 3, &rgba).await.unwrap();
    match next(&mut rx).await {
        ShareEvent::Image { width, height, rgba: got, .. } => {
            assert_eq!((width, height), (4, 3));
            assert_eq!(got, rgba);
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn unauthorized_sender_is_rejected() {
    let (a, b, intruder) = (identity(), identity(), identity());
    let dir = tempfile::tempdir().unwrap();
    let (_srv, addr, mut rx) = start(&b, &[&a], dir.path().into()).await;
    let sender = Sender::new(&intruder, allow(&[&b])).unwrap();
    let _ = sender.send_text(addr, Some(&b.fingerprint()), "evil").await; // may fail at handshake or at first read
    assert!(
        timeout(Duration::from_millis(500), rx.recv()).await.is_err(),
        "no event may be delivered for an unauthorized peer"
    );
}

#[tokio::test]
async fn sender_refuses_unknown_server() {
    let (a, b, other) = (identity(), identity(), identity());
    let dir = tempfile::tempdir().unwrap();
    let (_srv, addr, _rx) = start(&b, &[&a], dir.path().into()).await;
    // sender only trusts `other`, not the real server `b`
    let sender = Sender::new(&a, allow(&[&other])).unwrap();
    assert!(sender.send_text(addr, Some(&b.fingerprint()), "secret").await.is_err());
}

#[tokio::test]
async fn files_roundtrip_with_folders_and_no_overwrite() {
    let (a, b) = (identity(), identity());
    let src = tempfile::tempdir().unwrap();
    let dst = tempfile::tempdir().unwrap();
    std::fs::write(src.path().join("a.txt"), b"hello").unwrap();
    std::fs::create_dir_all(src.path().join("folder/sub")).unwrap();
    std::fs::write(src.path().join("folder/sub/b.bin"), vec![7u8; 700_000]).unwrap();
    std::fs::write(src.path().join("folder/empty.txt"), b"").unwrap();

    let (_srv, addr, mut rx) = start(&b, &[&a], dst.path().into()).await;
    let sender = Sender::new(&a, allow(&[&b])).unwrap();
    let paths = vec![src.path().join("a.txt"), src.path().join("folder")];
    for round in 0..2 {
        sender.send_files(addr, Some(&b.fingerprint()), paths.clone(), false, |_, _, _| {}).await.unwrap();
        loop {
            if let ShareEvent::FilesReceived { paths, roots, .. } = next(&mut rx).await {
                assert_eq!(paths.len(), 3, "round {round}");
                let folder = if round == 0 { "folder" } else { "folder (1)" };
                assert_eq!(roots[1], dst.path().join(folder));
                break;
            }
        }
    }
    assert_eq!(std::fs::read(dst.path().join("a.txt")).unwrap(), b"hello");
    assert_eq!(std::fs::read(dst.path().join("a (1).txt")).unwrap(), b"hello");
    assert_eq!(std::fs::read(dst.path().join("folder/sub/b.bin")).unwrap().len(), 700_000);
    assert!(dst.path().join("folder (1)/sub/b.bin").exists());
}

async fn raw_files(manifest: &[FileEntry], bodies: &[(&[u8], [u8; 32])]) -> (Vec<ShareEvent>, tempfile::TempDir, std::io::Result<()>) {
    let dst = tempfile::tempdir().unwrap();
    let (mut client, server) = tokio::io::duplex(1 << 20);
    let (tx, mut rx) = unbounded_channel();
    let dir = dst.path().to_path_buf();
    let task = tokio::spawn(handle(server, "peer".into(), dir, tx));
    write_header(&mut client, KIND_FILES).await.unwrap();
    write_manifest(&mut client, manifest).await.unwrap();
    for (body, digest) in bodies {
        client.write_all(body).await.unwrap();
        client.write_all(digest).await.unwrap();
    }
    client.flush().await.unwrap();
    let result = task.await.unwrap();
    let mut status = [0u8; 1];
    client.read_exact(&mut status).await.unwrap();
    assert_eq!(status[0] == STATUS_OK, result.is_ok());
    let mut events = Vec::new();
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }
    (events, dst, result)
}

fn sha(data: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(data).into()
}

#[tokio::test]
async fn traversal_names_are_rejected_before_writing() {
    for bad in ["../evil.txt", "a/../../evil.txt", "/abs.txt", "C:/evil.txt", "..\\evil.txt", "NUL"] {
        let manifest = [FileEntry { name: bad.into(), size: 3 }];
        let (events, dst, result) = raw_files(&manifest, &[(b"abc", sha(b"abc"))]).await;
        assert!(result.is_err(), "{bad:?} must fail");
        assert!(events.iter().any(|e| matches!(e, ShareEvent::Failed { .. })));
        assert_eq!(std::fs::read_dir(dst.path()).unwrap().count(), 0, "{bad:?} wrote something");
        let parent = dst.path().parent().unwrap();
        assert!(!parent.join("evil.txt").exists());
    }
}

#[tokio::test]
async fn checksum_mismatch_removes_everything() {
    let manifest = [
        FileEntry { name: "good.txt".into(), size: 3 },
        FileEntry { name: "folder/sub/bad.txt".into(), size: 3 },
    ];
    let (events, dst, result) =
        raw_files(&manifest, &[(b"abc", sha(b"abc")), (b"xyz", [0u8; 32])]).await;
    assert!(result.is_err());
    assert!(events.iter().any(|e| matches!(e, ShareEvent::Failed { .. })));
    assert!(!events.iter().any(|e| matches!(e, ShareEvent::FilesReceived { .. })));
    assert_eq!(std::fs::read_dir(dst.path()).unwrap().count(), 0, "all-or-nothing");
}

#[tokio::test]
async fn oversized_and_malformed_messages_fail_cleanly() {
    // text length above the cap
    let (mut client, server) = tokio::io::duplex(4096);
    let (tx, _rx) = unbounded_channel();
    let dir = tempfile::tempdir().unwrap();
    let task = tokio::spawn(handle(server, "p".into(), dir.path().into(), tx));
    write_header(&mut client, KIND_TEXT).await.unwrap();
    client.write_u32(MAX_TEXT + 1).await.unwrap();
    assert!(task.await.unwrap().is_err());

    // image with lying length
    let (mut client, server) = tokio::io::duplex(4096);
    let (tx, _rx) = unbounded_channel();
    let task = tokio::spawn(handle(server, "p".into(), dir.path().into(), tx));
    write_header(&mut client, KIND_IMAGE).await.unwrap();
    client.write_u32(10).await.unwrap();
    client.write_u32(10).await.unwrap();
    client.write_u64(u64::MAX).await.unwrap();
    assert!(task.await.unwrap().is_err());

    // wrong magic
    let (mut client, server) = tokio::io::duplex(4096);
    let (tx, _rx) = unbounded_channel();
    let task = tokio::spawn(handle(server, "p".into(), dir.path().into(), tx));
    client.write_all(b"HTTP/1.1 200").await.unwrap();
    assert!(task.await.unwrap().is_err());
}

#[tokio::test]
async fn write_helpers_match_reader() {
    let (mut client, server) = tokio::io::duplex(1 << 16);
    let (tx, mut rx) = unbounded_channel();
    let dir = tempfile::tempdir().unwrap();
    let task = tokio::spawn(handle(server, "p".into(), dir.path().into(), tx));
    write_text(&mut client, "x").await.unwrap();
    task.await.unwrap().unwrap();
    assert!(matches!(rx.recv().await, Some(ShareEvent::Text { .. })));

    // a file that shrinks while sending is an error on the sender side
    let f = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(f.path(), b"12").unwrap();
    let out = [Outgoing { disk: f.path().into(), name: "x".into(), size: 5 }];
    let mut sink = Vec::new();
    assert!(write_files(&mut sink, KIND_FILES, &out, |_, _| {}).await.is_err());
}

#[tokio::test]
async fn revoked_peer_cannot_reconnect_with_same_sender() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (a, b) = (identity(), identity());
    let dir = tempfile::tempdir().unwrap();
    let allowed = Arc::new(AtomicBool::new(true));
    let a_fp = a.fingerprint();
    let flag = allowed.clone();
    let authorize: Authorize = Arc::new(move |fp: &str| flag.load(Ordering::SeqCst) && fp == a_fp);
    let (tx, mut rx) = unbounded_channel();
    let srv = ShareServer::bind("127.0.0.1:0".parse().unwrap(), &b, authorize, dir.path().into(), tx)
        .await
        .unwrap();
    let sender = Sender::new(&a, allow(&[&b])).unwrap();
    sender.send_text(srv.local_addr, Some(&b.fingerprint()), "first").await.unwrap();
    assert!(matches!(next(&mut rx).await, ShareEvent::Text { .. }));
    allowed.store(false, Ordering::SeqCst); // revoke
    let _ = sender.send_text(srv.local_addr, Some(&b.fingerprint()), "second").await;
    assert!(timeout(Duration::from_millis(500), rx.recv()).await.is_err(), "revoked peer got through");
}

#[tokio::test]
async fn wrong_expected_fingerprint_is_refused() {
    let (a, b, c) = (identity(), identity(), identity());
    let dir = tempfile::tempdir().unwrap();
    let (_srv, addr, mut rx) = start(&b, &[&a], dir.path().into()).await;
    // both b and c are trusted by the sender, but we dial b while expecting c
    let sender = Sender::new(&a, allow(&[&b, &c])).unwrap();
    assert!(sender.send_text(addr, Some(&c.fingerprint()), "x").await.is_err());
    // the server may report the aborted connection, but never a delivered message
    while let Ok(Some(event)) = timeout(Duration::from_millis(300), rx.recv()).await {
        assert!(matches!(event, ShareEvent::Failed { .. }), "unexpected {event:?}");
    }
}

#[tokio::test]
async fn stop_aborts_running_transfers_and_removes_partial_files() {
    let (a, b) = (identity(), identity());
    let dst = tempfile::tempdir().unwrap();
    let (srv, addr, _rx) = start(&b, &[&a], dst.path().into()).await;
    let sender = Sender::new(&a, allow(&[&b])).unwrap();
    // connect and announce a big file but never send its body
    let mut s = sender.connect_for_test(addr, Some(&b.fingerprint())).await.unwrap();
    write_header(&mut s, KIND_FILES).await.unwrap();
    write_manifest(&mut s, &[FileEntry { name: "big.bin".into(), size: 1 << 30 }]).await.unwrap();
    s.write_all(&vec![1u8; 1000]).await.unwrap();
    s.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(std::fs::read_dir(dst.path()).unwrap().count(), 1, "partial file exists while running");
    srv.stop();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(std::fs::read_dir(dst.path()).unwrap().count(), 0, "partial file must be removed");
}
