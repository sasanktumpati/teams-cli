use super::*;
use std::io::{BufRead, BufReader};
use std::net::{TcpListener, TcpStream};
use std::thread;

fn serve(response: impl FnOnce(TcpStream) + Send + 'static) -> (ResolvedAttachment, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let att = direct_url_attachment(&format!("http://{}/sample.zip", listener.local_addr().unwrap()));
    let server = thread::spawn(move || {
        let (socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        for line in BufReader::new(&socket).lines() {
            if line.unwrap().is_empty() {
                break;
            }
        }
        response(socket);
    });
    (att, server)
}

fn progressing_download(timeout: Duration, interval: Duration) {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("result.zip");
    let size = CHUNK_SIZE * 2;
    let (att, server) = serve(move |mut socket| {
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {size}\r\n\r\n").unwrap();
        for i in 0..8 {
            if i > 0 {
                thread::sleep(interval);
            }
            socket.write_all(&[i; CHUNK_SIZE / 4]).unwrap();
        }
    });
    assert!(interval * 7 > timeout);
    let result = download_attachment(&att, dest.to_str(), size as u64, false, timeout).unwrap();
    server.join().unwrap();
    assert_eq!(result["sizeBytes"], size);
    let expected: Vec<u8> = (0..8).flat_map(|i| std::iter::repeat_n(i, CHUNK_SIZE / 4)).collect();
    assert_eq!(fs::read(&dest).unwrap(), expected);
    assert_eq!(fs::metadata(&dest).unwrap().permissions().mode() & 0o777, 0o600);
}

#[test]
fn download_timeout_restarts_on_progress() {
    progressing_download(Duration::from_millis(500), Duration::from_millis(110));
}

#[test]
#[ignore = "runs for 70 seconds to exercise the production timeout"]
fn download_can_exceed_sixty_seconds() {
    progressing_download(transport::READ_TIMEOUT, Duration::from_secs(10));
}

#[test]
fn stalled_download_reports_progress_and_preserves_destination() {
    for received in [13, CHUNK_SIZE + 13] {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("result.zip");
        fs::write(&dest, b"existing").unwrap();
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let (att, server) = serve(move |mut socket| {
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: 100000\r\n\r\n").unwrap();
            socket.write_all(&vec![1; received]).unwrap();
            let _ = wait.recv_timeout(Duration::from_secs(5));
        });
        let err = download_attachment(
            &att,
            dest.to_str(),
            DEFAULT_MAX_BYTES,
            false,
            Duration::from_millis(500),
        )
        .unwrap_err();
        drop(done);
        server.join().unwrap();
        assert!(err.0.contains("timeout: no network data"), "{err}");
        assert!(err.0.contains(&format!("{received} of 100000 bytes")), "{err}");
        assert!(err.0.contains("retry"), "{err}");
        assert_eq!(fs::read(&dest).unwrap(), b"existing");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}

#[test]
fn large_downloads_are_unlimited_unless_a_cap_is_requested() {
    check_download_size(5_368_709_120, DEFAULT_MAX_BYTES).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("result.zip");
    for dry_run in [true, false] {
        let (att, server) = serve(|mut socket| {
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: 5368709120\r\n\r\n").unwrap();
        });
        let result = download_attachment(&att, dest.to_str(), 2_147_483_648, dry_run, transport::READ_TIMEOUT);
        server.join().unwrap();
        if dry_run {
            assert_eq!(result.unwrap()["sizeBytes"], 5_368_709_120_u64);
        } else {
            let err = result.unwrap_err();
            assert!(err.0.contains("limit of 2147483648 bytes"), "{err}");
            assert!(err.0.contains("--max-bytes 5368709120"), "{err}");
        }
        assert!(!dest.exists());
    }
}

#[test]
fn unknown_size_still_enforces_limit_during_streaming() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("result.zip");
    let (att, server) = serve(|mut socket| {
        write!(socket, "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n").unwrap();
        socket.write_all(&[1; CHUNK_SIZE + 1]).unwrap();
    });
    let err = download_attachment(&att, dest.to_str(), CHUNK_SIZE as u64, false, transport::READ_TIMEOUT).unwrap_err();
    server.join().unwrap();
    assert!(err.0.contains("limit of 65536 bytes"), "{err}");
    assert!(err.0.contains("65537 bytes"), "{err}");
    assert!(err.0.contains("--max-bytes"), "{err}");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}
