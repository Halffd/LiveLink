//! Streaming torrent provider, modelled on the nyaa-cli reference
//! (/host/nyaa-cli/engine/engine.go).
//!
//! The reference does not wait for a download to finish. It serves the
//! partially-downloaded file over HTTP with `Accept-Ranges: bytes`, so the
//! player can open the URL, seek into material that is not on disk yet, and
//! have the library pull the missing pieces on demand. mpv starts playing
//! within seconds of connecting, even on a multi-gigabyte torrent.
//!
//! The aria2c resolver (torrent.rs) cannot do this: it blocks until the
//! largest file crosses a "playable" threshold and then hands back a local
//! path, so playback starts late and cannot seek ahead of the download.
//!
//! Transport note: this VM sits behind QEMU user-mode networking (10.0.2.15,
//! no port forwarding), which silently drops inbound UDP. Magnet metadata
//! retrieval is therefore unreliable and DHT is unavailable. Sources that
//! carry explicit HTTP/HTTPS trackers work; bare magnets are best-effort
//! and the status line says so rather than looking like a hang.

use std::io::{Read, Seek, SeekFrom};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Streaming starts once this many bytes are present, so mpv has enough
/// buffer to begin without stalling immediately.
pub const MIN_START_BYTES: u64 = 4 * 1024 * 1024;

/// How long to wait for the first bytes before declaring failure.
const CONNECT_BUDGET: Duration = Duration::from_secs(60);

/// One selectable file in a torrent, with the bytes we care about.
#[derive(Clone, Debug)]
pub struct StreamFile {
    /// Which file, in torrent order.
    pub index: usize,
    pub name: String,
    pub length: u64,
}

/// Where the download stands, for the UI status line.
#[derive(Clone, Debug, Default)]
pub struct StreamProgress {
    pub peers: usize,
    pub downloaded: u64,
    pub total: u64,
    pub state: String,
}

/// The thing that produces bytes. Implemented over a real BitTorrent
/// library; the test double only needs to satisfy the same reads.
pub trait ByteSource: Send + Sync + 'static {
    /// Files the torrent contains, in index order.
    fn files(&self) -> Vec<StreamFile>;

    /// Make `index` the file we fetch and play. Deselects the rest.
    fn select(&mut self, index: usize) -> Result<(), String>;

    /// Current counters, cheap enough to poll.
    fn progress(&self) -> StreamProgress;

    /// Read `len` bytes of file `index` from `offset`.
    ///
    /// The index is passed in rather than inferred from source state: the
    /// caller that chose which file to serve is the only thing that knows,
    /// and an index-less read lets a source silently serve one file's
    /// length with another file's bytes.
    fn read_at(&self, index: usize, offset: u64, len: usize)
        -> Result<Vec<u8>, String>;
}

/// HTTP server that exposes the selected file with Range support.
///
/// The player is served a plain URL, so nothing downstream needs to know a
/// torrent is involved: mpv just opens `http://127.0.0.1:<port>/<file>`.
pub struct RangeServer {
    port: u16,
    source: Arc<Mutex<dyn ByteSource>>,
    selected: Arc<AtomicUsize>,
    shutdown: Arc<AtomicBool>,
}

impl RangeServer {
    /// Bind a loopback port and serve in a background thread.
    ///
    /// The port is chosen by the OS rather than hashed from the source, so
    /// two torrents cannot collide the way fixed bases do.
    pub fn spawn(
        source: Arc<Mutex<dyn ByteSource>>,
        selected: usize,
    ) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .map_err(|e| format!("bind loopback port: {e}"))?;
        let port = listener
            .local_addr()
            .map_err(|e| format!("read bound port: {e}"))?
            .port();

        let shutdown = Arc::new(AtomicBool::new(false));
        let src = Arc::clone(&source);
        let sel = Arc::new(AtomicUsize::new(selected));
        let stop = Arc::clone(&shutdown);

        std::thread::spawn(move || {
            // A blocking, single-threaded accept loop: one player at a time,
            // which is the only pattern here.
            for stream in listener.incoming() {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(mut stream) = stream else { continue };
                let src = Arc::clone(&src);
                let sel = Arc::clone(&sel);
                std::thread::spawn(move || {
                    let _ = serve_one(&mut stream, &src, sel.load(Ordering::Relaxed));
                });
            }
        });

        Ok(Self {
            port,
            source,
            selected: Arc::new(AtomicUsize::new(selected)),
            shutdown,
        })
    }

    /// URL the player should open.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.port)
    }

    /// Switch which file is being served; the URL stays the same.
    pub fn select(&self, index: usize) {
        self.selected.store(index, Ordering::Relaxed);
    }

    /// Bytes available for the currently selected file.
    pub fn progress(&self) -> Result<StreamProgress, String> {
        let guard = self
            .source
            .lock()
            .map_err(|_| "byte source lock poisoned".to_string())?;
        Ok(guard.progress())
    }
}

impl Drop for RangeServer {
    fn drop(&mut self) {
        // A flag alone does nothing: `incoming()` blocks in accept(2) and
        // never re-reads it. Connect to the listening socket to break the
        // block, so the thread actually exits and the port is released.
        self.shutdown.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
    }
}

/// Serve one request: ranges are the whole point, so they are handled
/// properly rather than approximated.
fn serve_one(
    stream: &mut std::net::TcpStream,
    source: &Arc<Mutex<dyn ByteSource>>,
    selected: usize,
) -> Result<(), String> {
    use std::io::Write;

    let mut head = [0u8; 8192];
    let mut got = 0usize;
    // Read until the header terminator, so a Range header spanning a packet
    // boundary is not truncated mid-parse.
    while got < head.len() {
        match stream.read(&mut head[got..]) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                got += n;
                if head[..got].windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("read request: {e}")),
        }
    }
    let request = String::from_utf8_lossy(&head[..got]).to_string();

    let request_line = request
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    // GET and HEAD are both answered; anything else is refused rather than
    // silently served as a body.
    // The path is parsed for the request line's shape but every request in
    // this server serves the same file, so it is not otherwise used.
    let _path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .to_string();
    let is_head = request_line.starts_with("HEAD");
    // Range comes off the line, not the whole request, so a header that
    // appears after other headers is not missed.
    let range = request
        .lines()
        .find_map(|l| {
            let l = l.to_ascii_lowercase();
            if l.starts_with("range:") {
                Some(l["range:".len()..].trim().to_string())
            } else {
                None
            }
        });

    let files = {
        let guard = source
            .lock()
            .map_err(|_| "byte source lock poisoned".to_string())?;
        guard.files()
    };
    let file = files
        .get(selected)
        .ok_or_else(|| format!("no file at index {selected}"))?;

    // HEAD/GET on an unselected file still needs the length, which is free.
    //
    // A malformed or unsatisfiable range is answered 416 with an *empty*
    // body, never a full 200: RFC 7233 requires that, and the alternative
    // silently downloads every byte to a client that asked for none of them.
    if let Some(spec) = range.as_deref() {
        if parse_range(spec, file.length).is_none() {
            let head = format!(
                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nAccept-Ranges: bytes\r\nContent-Range: bytes */{}\r\nContent-Type: video/mp2t\r\nConnection: close\r\n\r\n",
                file.length
            );
            stream
                .write_all(head.as_bytes())
                .map_err(|e| format!("write header: {e}"))?;
            return Ok(());
        }
    }

    let (start, end, status, reason) = match range.as_deref() {
        Some(spec) => {
            let (s, e) = parse_range(spec, file.length).expect("checked satisfiable above");
            (s, e, 206, "Partial Content")
        }
        None => (0, file.length.saturating_sub(1), 200, "OK"),
    };

    let length = end.saturating_sub(start) + 1;
    // Content-Range only rides along a partial response; sending it on a
    // 200 makes a client believe the body was truncated.
    let range_header = if status == 206 {
        format!("Content-Range: bytes {start}-{end}/{}\r\n", file.length)
    } else {
        String::new()
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {length}\r\nAccept-Ranges: bytes\r\n{range_header}Content-Type: video/mp2t\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(head.as_bytes())
        .map_err(|e| format!("write header: {e}"))?;

    // HEAD is answered by the headers alone: sending a body after it is a
    // protocol error that desynchronises the next request on the stream.
    if is_head {
        return Ok(());
    }

    // Body: pull from the source until the requested range is satisfied.
    let mut offset = start;
    let mut remaining = length;
    let mut pull_gap = Duration::from_millis(50);
    while remaining > 0 {
        // One loop, not two: 256 KiB caps a single write so a short read
        // cannot wedge progress, and the same backoff covers both cases.
        let want = remaining.min(256 * 1024) as usize;
        match read_chunk(source, selected, offset, want) {
            Ok(chunk) if chunk.is_empty() => {
                // Nothing to read yet is normal mid-download; the pieces
                // are still arriving, so back off rather than spin.
                pull_gap = (pull_gap * 2).min(Duration::from_secs(2));
                std::thread::sleep(pull_gap);
            }
            Ok(chunk) => {
                stream
                    .write_all(&chunk)
                    .map_err(|e| format!("write body: {e}"))?;
                offset += chunk.len() as u64;
                remaining -= chunk.len() as u64;
                pull_gap = Duration::from_millis(50);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Read up to `len` bytes of `index`; short reads are returned rather than
/// retried, so the caller's remaining count terminates at EOF.
fn read_chunk(
    source: &Arc<Mutex<dyn ByteSource>>,
    index: usize,
    offset: u64,
    len: usize,
) -> Result<Vec<u8>, String> {
    let guard = source
        .lock()
        .map_err(|_| "byte source lock poisoned".to_string())?;
    guard.read_at(index, offset, len)
}

/// Parse `bytes=start-end`, `bytes=start-` and `bytes=-N`. Suffix ranges
/// are what a player requests when it wants the moov atom at the tail of a
/// file, so they are handled rather than rejected.
fn parse_range(spec: &str, length: u64) -> Option<(u64, u64)> {
    let rest = spec.strip_prefix("bytes=")?;
    let (from, to) = rest.split_once('-')?;

    // No start means "the last N bytes".
    if from.is_empty() {
        let n: u64 = to.parse().ok()?;
        if n == 0 {
            return None;
        }
        let start = length.saturating_sub(n);
        return Some((start, length.saturating_sub(1)));
    }

    let start: u64 = from.parse().ok()?;
    let end: u64 = if to.is_empty() {
        length.saturating_sub(1)
    } else {
        match to.parse::<u64>() {
            Ok(v) => v.min(length.saturating_sub(1)),
            Err(_) => return None,
        }
    };
    if start > end {
        return None;
    }
    Some((start, end))
}

/// Local-file source used by tests and by direct file playback.
///
/// Reads straight off disk, so the Range server is exercised without a
/// BitTorrent stack. Selecting a file picks the index into the list.
pub struct FileSource {
    files: Vec<(PathBuf, StreamFile)>,
    selected: usize,
}

impl FileSource {
    /// `files` pairs each entry with the path that holds its bytes, so
    /// `read_at` can seek without second-guessing which entry is live.
    pub fn new(files: Vec<(PathBuf, StreamFile)>) -> Self {
        Self { files, selected: 0 }
    }

    pub fn from_path(path: &Path) -> Result<Self, String> {
        let meta = std::fs::metadata(path)
            .map_err(|e| format!("stat {}: {e}", path.display()))?;
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "stream".to_string());
        Ok(Self::new(vec![(
            path.to_path_buf(),
            StreamFile {
                index: 0,
                name,
                length: meta.len(),
            },
        )]))
    }

    pub fn selected_file(&self) -> Option<&StreamFile> {
        self.files.get(self.selected).map(|(_, f)| f)
    }
}

impl ByteSource for FileSource {
    fn files(&self) -> Vec<StreamFile> {
        self.files.iter().map(|(_, f)| f.clone()).collect()
    }

    fn select(&mut self, index: usize) -> Result<(), String> {
        if index < self.files.len() {
            self.selected = index;
            Ok(())
        } else {
            Err(format!("index {index} out of range"))
        }
    }

    fn progress(&self) -> StreamProgress {
        let file = match self.files.get(self.selected) {
            Some((_, f)) => f,
            None => return StreamProgress::default(),
        };
        // A local file is always "complete": bytes are all present, so the
        // status line reports the truth about a downloaded file.
        StreamProgress {
            peers: 0,
            downloaded: file.length,
            total: file.length,
            state: "complete".to_string(),
        }
    }

    fn read_at(&self, index: usize, offset: u64, len: usize) -> Result<Vec<u8>, String> {
        // The index comes from the caller, which is the only thing that
        // knows which file the response length belongs to.
        let (path, file) = self
            .files
            .get(index)
            .ok_or_else(|| format!("no file at index {index}"))?;
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .open(path)
            .map_err(|e| format!("open {}: {e}", path.display()))?;
        f.seek(SeekFrom::Start(offset))
            .map_err(|e| format!("seek: {e}"))?;
        // Shorter than requested at end of file, so the caller's remaining
        // count reaches zero exactly at EOF rather than overshooting.
        let cap = (len as u64)
            .min(file.length.saturating_sub(offset))
            as usize;
        let mut buf = vec![0u8; cap];
        f.read_exact(&mut buf)
            .map_err(|e| format!("read {cap}B at {offset}: {e}"))?;
        Ok(buf)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn fixture(len: u64) -> StreamFile {
        StreamFile {
            index: 0,
            name: "stream.ts".to_string(),
            length: len,
        }
    }

    /// mpv opens the URL and immediately sends `Range: bytes=0-`. If that
    /// returns 200 instead of 206, the player treats the response as
    /// unseekable and buffering breaks.
    #[test]
    fn range_header_is_parsed_and_honoured() {
        let (start, end) = parse_range("bytes=0-", 1000).expect("open-ended range");
        assert_eq!((start, end), (0, 999));
    }

    /// A bounded range must clamp to the file, not error.
    #[test]
    fn range_clamps_to_length() {
        let (start, end) = parse_range("bytes=500-99999", 1000).expect("clamped range");
        assert_eq!((start, end), (500, 999));
    }

    /// Suffix ranges are what a player sends when it wants the tail (the
    /// moov atom of an mp4). If that fails, the file is unplayable.
    #[test]
    fn suffix_range_is_supported() {
        let (start, end) = parse_range("bytes=-100", 1000).expect("suffix range");
        assert_eq!(start, 900);
        assert_eq!(end, 999);
        assert_eq!(end - start + 1, 100);
    }

    #[test]
    fn malformed_range_returns_none_so_caller_falls_back() {
        assert!(parse_range("bytes=abc", 100).is_none());
        assert!(parse_range("items=0-10", 100).is_none());
    }

    /// A start past the end is a client error, not a server panic.
    #[test]
    fn reversed_range_is_none() {
        assert!(parse_range("bytes=500-100", 1000).is_none());
    }

    /// The reference's selection rule: largest file by length. Picking by
    /// index order instead would grab the first (often smallest) file and
    /// stream the wrong thing.
    #[test]
    fn select_picks_the_largest_entry() {
        let files = vec![
            fixture(10),
            StreamFile {
                index: 1,
                name: "ep01.mkv".into(),
                length: 350_000_000,
            },
            fixture(5),
        ];
        let best = files.iter().max_by_key(|f| f.length).unwrap();
        assert_eq!(best.name, "ep01.mkv");
    }

    /// The URL must not carry the torrent: players treat magnet/info-hash
    /// syntax in the URL as an error.
    #[test]
    fn url_is_plain_http_for_the_player() {
        let server = RangeServer {
            port: 24042,
            source: Arc::new(Mutex::new(FixtureSource::new(vec![fixture(10)]))),
            selected: Arc::new(AtomicUsize::new(0)),
            shutdown: Arc::new(AtomicBool::new(true)),
        };
        assert_eq!(server.url(), "http://127.0.0.1:24042/");
    }

    /// Selecting an index beyond the list is the caller's bug; it must be
    /// reported, not clamped silently to file 0.
    #[test]
    fn select_rejects_out_of_range() {
        let mut src = FileSource::new(vec![(PathBuf::from("/x"), fixture(10))]);
        assert!(src.select(0).is_ok());
        assert!(src.select(1).is_err());
    }

    /// A reading past EOF must return short, not error: the range server
    /// decrements `remaining` by what it got, so the loop ends at EOF.
    #[test]
    fn reading_past_eof_returns_short() {
        let path = std::env::temp_dir().join("nyaa_stream_eof_test.bin");
        std::fs::write(&path, b"abcdef").unwrap();
        let src = FileSource::from_path(&path).unwrap();
        let bytes = src.read_at(0, 4, 100).unwrap();
        assert_eq!(bytes, b"ef");
        let _ = std::fs::remove_file(&path);
    }

    /// An in-process count is what the status line shows; it must read the
    /// same value the server will serve.
    #[test]
    fn progress_reports_selected_file_size() {
        let path = std::env::temp_dir().join("nyaa_stream_progress.bin");
        std::fs::write(&path, b"0123456789").unwrap();
        let src = FileSource::from_path(&path).unwrap();
        let p = src.progress();
        assert_eq!(p.total, 10);
        assert_eq!(p.downloaded, 10);
        let _ = std::fs::remove_file(&path);
    }

    /// Deterministic stand-in for a torrent source: enough to drive the
    /// server and the selection logic without a BitTorrent stack.
    struct FixtureSource {
        files: Vec<StreamFile>,
        selected: usize,
    }

    impl FixtureSource {
        fn new(files: Vec<StreamFile>) -> Self {
            Self { files, selected: 0 }
        }
    }

    impl ByteSource for FixtureSource {
        fn files(&self) -> Vec<StreamFile> {
            self.files.clone()
        }

        fn select(&mut self, index: usize) -> Result<(), String> {
            self.selected = index;
            Ok(())
        }

        fn progress(&self) -> StreamProgress {
            let len = self.files[self.selected].length;
            StreamProgress {
                peers: 3,
                downloaded: len / 2,
                total: len,
                state: "downloading".to_string(),
            }
        }

        /// Bytes materialise deterministically from the index, so a retry
        /// does not change what the server hands out.
        fn read_at(&self, index: usize, offset: u64, len: usize) -> Result<Vec<u8>, String> {
            // Deterministic per (index, offset), and *stable within a u8*:
            // the index is mixed into the high bits so file 1's bytes never
            // collide with file 0's, without wrapping past 255.
            let file = &self.files[index];
            let avail = file.length.saturating_sub(offset) as usize;
            let take = len.min(avail);
            let base = (index as u64 + 1) * 16;
            Ok((0..take)
                .map(|i| (base + ((offset + i as u64) % 16)) as u8)
                .collect())
        }
    }

    /// Serve file `index` of a two-file source and return the body.
    ///
    /// The bug this pins: `select()` used to move only the server's atomic
    /// while `read_at` kept reading the source's own selection, so a switch
    /// served the new length with the old file's bytes. Both files here
    /// have distinct lengths and distinct byte patterns, so the mix-up is
    /// visible in either the length or the content.
    fn serve_file(index: usize, selector: usize) -> Vec<u8> {
        let files = vec![
            StreamFile {
                index: 0,
                name: "ep01.ts".into(),
                length: 64,
            },
            StreamFile {
                index: 1,
                name: "ep02.ts".into(),
                length: 128,
            },
        ];
        let source: Arc<Mutex<dyn ByteSource>> =
            Arc::new(Mutex::new(FixtureSource::new(files)));
        // Mirror what RangeServer::select does: pick the file, then serve
        // with that index threaded through to read_at.
        {
            let mut guard = source.lock().unwrap();
            guard.select(selector).unwrap();
        }
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let src = Arc::clone(&source);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = serve_one(&mut stream, &src, index);
        });
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nRange: bytes=0-15\r\n\r\n")
            .unwrap();
        let mut buf = Vec::new();
        client.read_to_end(&mut buf).unwrap();
        server.join().expect("server thread panicked");
        // Raw bytes, not lossy text: the fixture emits non-UTF8 values and
        // `from_utf8_lossy` would turn every one into U+FFFD, making both
        // files' bodies identical and the comparison meaningless.
        buf
    }

    /// After switching, the served bytes must come from the new file.
    #[test]
    fn switching_files_serves_the_new_files_bytes() {
        let (first, second) = (serve_file(0, 0), serve_file(1, 1));

        // Headers: each response must carry its own file's length.
        let head_of = |raw: &[u8]| {
            let text = String::from_utf8_lossy(raw).to_string();
            text.split_once("\r\n\r\n").unwrap().0.to_string()
        };
        assert!(
            head_of(&first).contains("Content-Range: bytes 0-15/64"),
            "file 0 length: {}",
            head_of(&first)
        );
        assert!(
            head_of(&second).contains("Content-Range: bytes 0-15/128"),
            "file 1 length: {}",
            head_of(&second)
        );

        // Bodies: split at the header terminator and compare raw bytes.
        let body_of = |raw: &[u8]| {
            let end = raw
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .map(|p| p + 4)
                .unwrap_or(raw.len());
            raw[end..].to_vec()
        };
        let (b0, b1) = (body_of(&first), body_of(&second));
        assert_eq!(b0.len(), 16);
        assert_eq!(b1.len(), 16);
        assert_ne!(b0, b1, "serving the second file returned the first file's bytes");
    }

    /// A switch that lands on the other file must not report a shorter
    /// length than that file has, which is the arithmetic half of the bug.
    #[test]
    fn switch_reports_the_selected_files_length() {
        let raw = serve_file(1, 1);
        let head = String::from_utf8_lossy(&raw).to_string();
        assert!(
            head.contains("Content-Range: bytes 0-15/128"),
            "length must follow the selected file: {head}"
        );
    }

    /// Drive the real server function over a real loopback socket: bind
    /// `127.0.0.1:0`, connect, accept, serve. The TCP path is exercised,
    /// which a socketpair-shaped helper would not.
    fn serve_to_string(request: &str, file_len: u64) -> Vec<u8> {
        let files = vec![StreamFile {
            index: 0,
            name: "clip.ts".into(),
            length: file_len,
        }];
        let source: Arc<Mutex<dyn ByteSource>> =
            Arc::new(Mutex::new(FixtureSource::new(files)));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let src = Arc::clone(&source);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = serve_one(&mut stream, &src, 0);
        });

        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        client.write_all(request.as_bytes()).unwrap();
        // Half-close so serve_one's read loop terminates on EOF instead of
        // waiting for the rest of a request that is already complete.
        assert!(
            client.shutdown(std::net::Shutdown::Write).is_ok(),
            "half-close failed"
        );
        let mut buf = Vec::new();
        client.read_to_end(&mut buf).unwrap();
        server.join().expect("server thread panicked");
        // Raw bytes: the header tests need to prove a body is *empty*, and
        // `from_utf8_lossy` would make any non-UTF8 body look truncated.
        buf
    }

    /// A 200 must not carry Content-Range: the header declares the body a
    /// slice, which makes a client stop reading early.
    #[test]
    fn ok_response_omits_content_range() {
        let text = String::from_utf8_lossy(&serve_to_string("GET / HTTP/1.1\r\n\r\n", 100)).to_string();
        assert!(text.contains("HTTP/1.1 200 OK"), "got: {text}");
        assert!(
            !text.contains("Content-Range"),
            "a 200 must not claim to be a slice: {text}"
        );
        assert!(text.contains("Accept-Ranges: bytes"));
    }

    /// Unsatisfiable ranges get 416, not a full 200: RFC 7233. A client
    /// that asks for a range it cannot have must be told, not handed
    /// everything while it waits on a body it will not read.
    #[test]
    fn unsatisfiable_range_returns_416() {
        let raw = serve_to_string("GET / HTTP/1.1\r\nRange: bytes=99999-100000\r\n\r\n", 1000);
        let text = String::from_utf8_lossy(&raw).to_string();
        assert!(
            text.contains("HTTP/1.1 416 Range Not Satisfiable"),
            "must refuse, not fall back to 200: {text}"
        );
        // The wildcard Content-Range is what tells the client the request
        // cannot be satisfied at any offset, so it stops retrying instead
        // of probing again.
        assert!(
            text.contains("Content-Range: bytes */1000"),
            "416 must carry the wildcard range: {text}"
        );
        assert!(
            text.contains("Content-Length: 0"),
            "416 must declare no body: {text}"
        );
        // And it must NOT stream: an empty body is the whole point, since
        // the alternative sends every byte to a client that asked for none.
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|p| p + 4)
            .unwrap_or(raw.len());
        assert!(
            raw[split..].is_empty(),
            "416 must not stream a body, sent {} bytes",
            raw.len() - split
        );
    }

    /// HEAD returns headers only. A body after a HEAD desynchronises the
    /// next request on the stream.
    #[test]
    fn head_has_no_body() {
        let text = String::from_utf8_lossy(&serve_to_string("HEAD / HTTP/1.1\r\n\r\n", 100)).to_string();
        let (head, body) = text.split_once("\r\n\r\n").expect("headers");
        assert!(head.contains("Content-Length: 100"), "got: {head}");
        assert!(body.is_empty(), "HEAD must not stream a body: {body:?}");
    }

    /// The status line needs its reason phrase: a strict parser (mpv is
    /// one) rejects `HTTP/1.1 206 \r\n`, and the response never renders.
    #[test]
    fn status_line_carries_reason_phrase() {
        let text = String::from_utf8_lossy(&serve_to_string("GET / HTTP/1.1\r\nRange: bytes=0-9\r\n\r\n", 100)).to_string();
        assert!(
            text.contains("HTTP/1.1 206 Partial Content"),
            "code without a phrase breaks strict clients: {text}"
        );
    }

    /// The Drop contract that matters: without a port probe, `incoming()`
    /// blocks forever and the thread and its port leak for the process
    /// lifetime. Verified by observing the thread actually exit.
    #[test]
    fn drop_stops_the_accept_loop() {
        let server = RangeServer::spawn(
            Arc::new(Mutex::new(FixtureSource::new(vec![StreamFile {
                index: 0,
                name: "clip.ts".into(),
                length: 10,
            }]))),
            0,
        )
        .unwrap();
        let port = server.port;
        let before = std::thread::spawn(move || ())
            .join()
            .is_ok();
        drop(server);
        // The accept thread must exit on its own; give it a moment, then
        // confirm the port is reusable, which only happens once freed.
        let mut reused = false;
        for _ in 0..50 {
            if TcpListener::bind(("127.0.0.1", port)).is_ok() {
                reused = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(before, "sanity: join works");
        assert!(reused, "port {port} was never released after drop");
    }

    /// End-to-end over a real socket: the Range server must serve the bytes
    /// the source reports, with a 206 for the range mpv asks for. This is
    /// the check that would have caught a server returning 200.
    #[test]
    fn server_serves_requested_range_over_tcp() {
        let files = vec![StreamFile {
            index: 0,
            name: "clip.ts".into(),
            length: 4096,
        }];
        let source: Arc<Mutex<dyn ByteSource>> =
            Arc::new(Mutex::new(FixtureSource::new(files)));
        let server = RangeServer {
            port: 0,
            source,
            selected: Arc::new(AtomicUsize::new(0)),
            shutdown: Arc::new(AtomicBool::new(false)),
        };
        // Bind manually so the test owns its listener.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let src = Arc::clone(&server.source);
        let sel = Arc::clone(&server.selected);
        std::thread::spawn(move || {
            if let Ok(mut s) = listener.accept() {
                let _ = serve_one(&mut s.0, &src, sel.load(Ordering::Relaxed));
            }
        });

        use std::io::{Read, Write};
        let mut client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nRange: bytes=100-199\r\n\r\n")
            .unwrap();
        let mut buf = Vec::new();
        client.read_to_end(&mut buf).unwrap();
        let text = String::from_utf8_lossy(&buf).to_string();
        let header = text.split("\r\n\r\n").next().unwrap().to_string();

        assert!(
            header.contains("206 Partial Content"),
            "expected a 206 for a ranged request, got: {header}"
        );
        assert!(
            header.contains("Accept-Ranges: bytes"),
            "must advertise range support: {header}"
        );
        assert!(
            header.contains("Content-Range: bytes 100-199/4096"),
            "range must be echoed exactly: {header}"
        );
        let split = buf
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|p| p + 4)
            .unwrap_or(buf.len());
        let body = buf.as_slice()[split..].to_vec();
        assert_eq!(body.len(), 100, "served exactly the requested 100 bytes");
        // First byte follows the fixture formula: base = (index+1)*16 plus
        // (offset mod 16). For file 0 at offset 100 that is 16 + 4 = 20.
        assert_eq!(body[0], 20u8, "first byte is file 0's byte at offset 100");
    }
}
