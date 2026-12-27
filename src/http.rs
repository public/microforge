//! mf's HTTP server (mf-gah.9), on hyper and tokio, with a small blocking face: a handler gets a
//! [`Request`] on a thread of its own, reads its body as a `Read`, and answers with a
//! [`Response`] whose body is any `Read`. The forge's code stays synchronous.
//!
//! What tiny_http, before it, couldn't do, and this does:
//!
//! - a client must send its request headers within `Timeouts::header`, and an idle kept-alive
//!   connection is closed after it too;
//! - a body that stops arriving for `Timeouts::io` fails the handler's read; a client that stops
//!   reading what mf sends for `Timeouts::io` has its connection closed;
//! - a request answered before its body was read doesn't have the rest read first: the
//!   connection simply isn't kept alive;
//! - TLS in the same process (tokio-rustls), handshakes within `Timeouts::header`;
//! - at most `Timeouts::max_conns` connections at once: past that, new ones are closed at once.

use bytes::Bytes;
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::io::Read;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{Semaphore, mpsc, oneshot};

/// The process's runtime: a few threads for the network; handlers run on its blocking pool.
fn rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("mf-http")
            .max_blocking_threads(2048)
            .enable_all()
            .build()
            .expect("starting mf's HTTP runtime")
    })
}

#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    /// To send a request's headers (and a TLS handshake); an idle kept-alive connection closes after it.
    pub header: Duration,
    /// The longest a body may stall, either way.
    pub io: Duration,
    /// Connections at once.
    pub max_conns: usize,
    /// Connections one client address may hold before sending a request head (see `AnonSlot`).
    pub anon_per_ip: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Method {
    Get,
    Head,
    Post,
    Put,
    Delete,
    Other(String),
}

impl std::fmt::Display for Method {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Method {
    pub fn as_str(&self) -> &str {
        match self {
            Method::Get => "GET",
            Method::Head => "HEAD",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Delete => "DELETE",
            Method::Other(s) => s,
        }
    }

    fn of(m: &hyper::Method) -> Method {
        match *m {
            hyper::Method::GET => Method::Get,
            hyper::Method::HEAD => Method::Head,
            hyper::Method::POST => Method::Post,
            hyper::Method::PUT => Method::Put,
            hyper::Method::DELETE => Method::Delete,
            ref o => Method::Other(o.as_str().to_string()),
        }
    }
}

pub struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Box<dyn Read + Send>,
    len: Option<u64>,
}

impl Response {
    pub fn new(status: u16, headers: Vec<(String, String)>, body: Box<dyn Read + Send>, len: Option<u64>) -> Response {
        Response { status, headers, body, len }
    }

    /// The body read whole (tests).
    #[cfg(test)]
    pub fn into_body_string(mut self) -> String {
        let mut s = String::new();
        self.body.read_to_string(&mut s).unwrap();
        s
    }

    /// The first header of that name (tests).
    #[cfg(test)]
    pub fn header_value(&self, name: &str) -> Option<String> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone())
    }

    pub fn from_data(data: impl Into<Vec<u8>>) -> Response {
        let data = data.into();
        let len = data.len() as u64;
        Response::new(200, vec![], Box::new(std::io::Cursor::new(data)), Some(len))
    }

    pub fn from_string(s: impl Into<String>) -> Response {
        Response::from_data(s.into().into_bytes()).with_header("Content-Type", "text/plain; charset=utf-8")
    }

    pub fn from_file(f: std::fs::File) -> Response {
        let len = f.metadata().ok().map(|m| m.len());
        Response::new(200, vec![], Box::new(f), len)
    }

    pub fn with_status_code(mut self, status: u16) -> Response {
        self.status = status;
        self
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Response {
        self.add_header(name, value);
        self
    }

    pub fn add_header(&mut self, name: &str, value: &str) {
        self.headers.push((name.to_string(), value.to_string()));
    }
}

/// A request, on the handler's own thread. Answer it with [`Request::respond`]; one dropped
/// unanswered gets a 500.
pub struct Request {
    method: Method,
    url: String,
    headers: hyper::HeaderMap,
    remote: Option<SocketAddr>,
    /// Whether this connection is TLS: an href mf hands back has to say the scheme the client
    /// reached it by (git-lfs's batch actions are absolute URLs, mf-1l2.1).
    secure: bool,
    len: Option<u64>,
    body: BodyReader,
    reply: Option<oneshot::Sender<Response>>,
}

impl Request {
    /// The path and query, as sent.
    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn method(&self) -> &Method {
        &self.method
    }

    /// A header's value, by name in any case; None if absent or not text.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    /// Content-Length, when the client sent one.
    pub fn body_length(&self) -> Option<u64> {
        self.len
    }

    pub fn remote_addr(&self) -> Option<SocketAddr> {
        self.remote
    }

    /// Whether the client reached mf over TLS on this connection.
    pub fn secure(&self) -> bool {
        self.secure
    }

    pub fn as_reader(&mut self) -> &mut BodyReader {
        &mut self.body
    }

    /// Take the body into memory now, before the handler needs it: at most `max` bytes (the rest
    /// is not read), and all of it within `total`, however slowly the client sends: an error
    /// (TimedOut) once that has passed. The handler's reads of it then never wait on the client.
    /// Call it from a handler thread (it blocks on mf's runtime).
    pub fn buffer_body(&mut self, max: usize, total: Duration) -> std::io::Result<()> {
        let handle = tokio::runtime::Handle::try_current().map_err(std::io::Error::other)?;
        let deadline = tokio::time::Instant::now() + total;
        let mut got = Vec::new();
        while got.len() < max && !self.body.done {
            let next = if self.body.cur.is_empty() {
                match handle.block_on(tokio::time::timeout_at(deadline, self.body.rx.recv())) {
                    Err(_) => return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, format!("the request body did not arrive within {}s", total.as_secs()))),
                    Ok(n) => n,
                }
            } else {
                Some(Ok(std::mem::take(&mut self.body.cur)))
            };
            match next {
                Some(Ok(b)) => got.extend_from_slice(&b),
                Some(Err(e)) => return Err(e),
                None => self.body.done = true,
            }
        }
        got.truncate(max);
        let (_, rx) = mpsc::channel(1);
        self.body = BodyReader { rx, cur: Bytes::from(got), done: true };
        Ok(())
    }

    pub fn respond(mut self, r: Response) -> std::io::Result<()> {
        if let Some(tx) = self.reply.take() {
            let _ = tx.send(r);
        }
        Ok(())
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        if let Some(tx) = self.reply.take() {
            let _ = tx.send(Response::from_string("").with_status_code(500));
        }
    }
}

/// A request's body as it arrives: a read fails once nothing has come for `Timeouts::io`.
pub struct BodyReader {
    rx: mpsc::Receiver<std::io::Result<Bytes>>,
    cur: Bytes,
    done: bool,
}

impl Read for BodyReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if !self.cur.is_empty() {
                let n = buf.len().min(self.cur.len());
                buf[..n].copy_from_slice(&self.cur[..n]);
                self.cur = self.cur.slice(n..);
                return Ok(n);
            }
            if self.done {
                return Ok(0);
            }
            match self.rx.blocking_recv() {
                Some(Ok(b)) => self.cur = b,
                Some(Err(e)) => {
                    self.done = true;
                    return Err(e);
                }
                None => {
                    self.done = true;
                    return Ok(0);
                }
            }
        }
    }
}

/// Moves a request's body from hyper to its handler, failing it once it stalls for `io`. Ends
/// when the handler stops wanting it.
async fn pump(mut body: Incoming, tx: mpsc::Sender<std::io::Result<Bytes>>, io: Duration) {
    use http_body_util::BodyExt;
    loop {
        match tokio::time::timeout(io, body.frame()).await {
            Err(_) => {
                let e = std::io::Error::new(std::io::ErrorKind::TimedOut, format!("the client sent nothing of its body for {}s", io.as_secs()));
                let _ = tx.send(Err(e)).await;
                return;
            }
            Ok(None) => return,
            Ok(Some(Err(e))) => {
                let _ = tx.send(Err(std::io::Error::other(e))).await;
                return;
            }
            Ok(Some(Ok(f))) => {
                if let Ok(d) = f.into_data()
                    && tx.send(Ok(d)).await.is_err() {
                        return;
                    }
            }
        }
    }
}

/// A response body fed from a handler's `Read` on a blocking thread.
struct ChanBody {
    rx: mpsc::Receiver<std::io::Result<Bytes>>,
    len: Option<u64>,
}

impl Body for ChanBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(Ok(b))) => Poll::Ready(Some(Ok(Frame::data(b)))),
            Poll::Ready(Some(Err(e))) => Poll::Ready(Some(Err(e))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }

    fn size_hint(&self) -> SizeHint {
        self.len.map(SizeHint::with_exact).unwrap_or_default()
    }
}

fn into_hyper(r: Response, io: Duration) -> hyper::Response<ChanBody> {
    let (tx, rx) = mpsc::channel::<std::io::Result<Bytes>>(4);
    let mut body = r.body;
    let handle = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let item = match body.read(&mut buf) {
                Ok(0) => return,
                Ok(n) => Ok(Bytes::copy_from_slice(&buf[..n])),
                Err(e) => Err(e),
            };
            let failed = item.is_err();
            // The client must keep taking what's sent: a stall of `io` ends the response.
            match handle.block_on(tokio::time::timeout(io, tx.send(item))) {
                Ok(Ok(())) if !failed => {}
                _ => return,
            }
        }
    });
    let mut b = hyper::Response::builder().status(r.status);
    for (k, v) in &r.headers {
        b = b.header(k.as_str(), v.as_str());
    }
    if let Some(n) = r.len {
        b = b.header(hyper::header::CONTENT_LENGTH, n);
    }
    b.body(ChanBody { rx, len: r.len }).unwrap_or_else(|_| {
        let (_, rx) = mpsc::channel(1);
        let mut resp = hyper::Response::new(ChanBody { rx, len: Some(0) });
        *resp.status_mut() = hyper::StatusCode::INTERNAL_SERVER_ERROR;
        resp
    })
}

/// A connection whose writes fail once one has waited `io` for the client to take it.
struct TimedIo<T> {
    inner: T,
    io: Duration,
    stalled: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<T> TimedIo<T> {
    fn poll_stall<R>(&mut self, cx: &mut Context<'_>, p: Poll<std::io::Result<R>>) -> Poll<std::io::Result<R>> {
        match p {
            Poll::Pending => {
                let io = self.io;
                let s = self.stalled.get_or_insert_with(|| Box::pin(tokio::time::sleep(io)));
                if s.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "the client stopped reading")));
                }
                Poll::Pending
            }
            ready => {
                self.stalled = None;
                ready
            }
        }
    }
}

use std::future::Future;

impl<T: AsyncRead + Unpin> AsyncRead for TimedIo<T> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for TimedIo<T> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let p = Pin::new(&mut self.inner).poll_write(cx, buf);
        self.poll_stall(cx, p)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let p = Pin::new(&mut self.inner).poll_flush(cx);
        self.poll_stall(cx, p)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

pub type Handler = Arc<dyn Fn(Request) + Send + Sync>;

/// The default for `Timeouts::anon_per_ip`: the most connections one client address may hold that
/// have not yet sent a request head. Such a connection is anonymous and may be stalling. Past the
/// cap, new ones from that address are closed at once, so a few slow clients can't use up every
/// connection (`Timeouts::max_conns`) that other clients need. A connection stops counting when its
/// first request head arrives. Clients behind one proxy share an address, so the cap is generous
/// (a burst of that many handshakes at once is not a stall) and `[serve] anon_per_ip` sets it.
pub const ANON_PER_IP: usize = 64;

type AnonCounts = Arc<std::sync::Mutex<std::collections::HashMap<std::net::IpAddr, usize>>>;

/// One connection's place in its address's count of connections with no request yet.
struct AnonSlot {
    counts: AnonCounts,
    ip: std::net::IpAddr,
}

impl AnonSlot {
    fn take(counts: &AnonCounts, ip: std::net::IpAddr, cap: usize) -> Option<AnonSlot> {
        let mut m = counts.lock().unwrap();
        let n = m.entry(ip).or_insert(0);
        if *n >= cap {
            return None;
        }
        *n += 1;
        Some(AnonSlot { counts: counts.clone(), ip })
    }
}

impl Drop for AnonSlot {
    fn drop(&mut self) {
        let mut m = self.counts.lock().unwrap();
        if let Some(n) = m.get_mut(&self.ip) {
            *n -= 1;
            if *n == 0 {
                m.remove(&self.ip);
            }
        }
    }
}

async fn serve_conn<S>(stream: S, remote: Option<SocketAddr>, secure: bool, t: Timeouts, h: Handler, anon: Option<AnonSlot>)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let anon = Arc::new(std::sync::Mutex::new(anon));
    let svc = hyper::service::service_fn(move |req: hyper::Request<Incoming>| {
        let h = h.clone();
        // The first request head has arrived: this connection no longer counts as anonymous.
        drop(anon.lock().unwrap().take());
        async move {
            let (parts, body) = req.into_parts();
            let len = parts.headers.get(hyper::header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.parse().ok());
            let (btx, brx) = mpsc::channel(4);
            tokio::spawn(pump(body, btx, t.io));
            let (rtx, rrx) = oneshot::channel();
            let url = parts.uri.path_and_query().map(|p| p.as_str().to_string()).unwrap_or_else(|| "/".into());
            let r = Request {
                method: Method::of(&parts.method),
                url,
                headers: parts.headers,
                remote,
                secure,
                len,
                body: BodyReader { rx: brx, cur: Bytes::new(), done: false },
                reply: Some(rtx),
            };
            tokio::task::spawn_blocking(move || h(r));
            let resp = rrx.await.unwrap_or_else(|_| Response::from_string("").with_status_code(500));
            Ok::<_, std::convert::Infallible>(into_hyper(resp, t.io))
        }
    });
    let io = TokioIo::new(TimedIo { inner: stream, io: t.io, stalled: None });
    let _ = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(t.header)
        .serve_connection(io, svc)
        .await;
}

/// A server running in the background.
pub struct Server {
    pub addr: SocketAddr,
}

/// Listen on `listen` (TLS when `tls` is given) and hand each request to `h`.
pub fn serve(listen: &str, tls: Option<Arc<rustls::ServerConfig>>, t: Timeouts, h: Handler) -> anyhow::Result<Server> {
    use anyhow::Context as _;
    let std_l = std::net::TcpListener::bind(listen).with_context(|| format!("listening on {listen}"))?;
    std_l.set_nonblocking(true)?;
    let addr = std_l.local_addr()?;
    let acceptor = tls.map(tokio_rustls::TlsAcceptor::from);
    let conns = Arc::new(Semaphore::new(t.max_conns));
    let anon_counts: AnonCounts = Default::default();
    let _guard = rt().enter();
    let l = tokio::net::TcpListener::from_std(std_l)?;
    rt().spawn(async move {
        loop {
            let Ok((s, remote)) = l.accept().await else {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            };
            // Past the cap, a connection is closed at once, not served.
            let Ok(permit) = conns.clone().try_acquire_owned() else {
                drop(s);
                continue;
            };
            let Some(slot) = AnonSlot::take(&anon_counts, remote.ip(), t.anon_per_ip) else {
                drop(s);
                continue;
            };
            let _ = s.set_nodelay(true);
            let (h, acceptor) = (h.clone(), acceptor.clone());
            tokio::spawn(async move {
                let _permit = permit;
                match acceptor {
                    None => serve_conn(s, Some(remote), false, t, h, Some(slot)).await,
                    Some(a) => {
                        if let Ok(Ok(tls)) = tokio::time::timeout(t.header, a.accept(s)).await {
                            serve_conn(tls, Some(remote), true, t, h, Some(slot)).await;
                        }
                    }
                }
            });
        }
    });
    Ok(Server { addr })
}

impl Server {
    /// Never returns: for `mf serve`, whose servers run in the background.
    pub fn wait_forever(&self) -> ! {
        loop {
            std::thread::park();
        }
    }
}
