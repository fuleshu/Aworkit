//! The listener: binding, the accept loop, request limits and shutdown.
//!
//! One synchronous server for every Resident. It is created when the supervisor
//! tick sees at least one enabled `api` source of a Resident that accepts
//! triggers, and destroyed when it sees none, when the bind fails, or when the
//! runtime is dropped.
//!
//! The listener is a thin adapter, not an executor: it validates the request
//! shape, calls one route handler, and writes the handler's JSON. No request can
//! name a tool, a path or a credential, and an identifier segment is never used
//! as a filesystem path.
//!
//! Threading model: the accept thread holds a [`Weak`] reference to the desktop
//! runtime and upgrades it per request, so owning this listener can never keep a
//! runtime alive. Dropping it stops the accept loop, unblocks the socket and
//! joins the thread — including in tests.

use std::{
    io::Read,
    net::SocketAddr,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use tiny_http::{Header, ListenAddr, Method, Request, Response, Server, StatusCode};

use super::super::super::super::service::DesktopRuntime;
use super::model::{ApiFailure, MAX_BODY_BYTES};
use super::routes;

/// How long the accept loop waits for a request before re-checking shutdown.
const ACCEPT_POLL: Duration = Duration::from_millis(250);

/// One bound listener and the thread serving it.
pub(crate) struct RunningServer {
    address: SocketAddr,
    server: Arc<Server>,
    shutdown: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl RunningServer {
    /// The address the socket actually landed on, e.g. `127.0.0.1:8765`.
    #[cfg(test)]
    pub(crate) fn address(&self) -> SocketAddr {
        self.address
    }

    pub(crate) fn display_address(&self) -> String {
        self.address.to_string()
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        // Wake a blocked accept so shutdown does not wait for a poll interval.
        self.server.unblock();
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                eprintln!("aworkit: the Resident API listener thread panicked");
            }
        }
    }
}

/// Binds `127.0.0.1:<port>` and starts the accept loop.
///
/// `port` 0 binds an ephemeral port; tests read [`RunningServer::address`] to
/// learn it. A bind failure is returned verbatim so the caller can pause the
/// Residents that depend on it, and it never falls back to another port.
pub(crate) fn start(
    runtime: Weak<Mutex<DesktopRuntime>>,
    port: u16,
) -> Result<RunningServer, String> {
    let bind = format!("127.0.0.1:{port}");
    let server = Server::http(&bind)
        .map_err(|error| format!("the Resident API could not listen on {bind}: {error}"))?;
    let address = match server.server_addr() {
        ListenAddr::IP(address) => address,
        #[cfg(unix)]
        other => {
            return Err(format!(
                "the Resident API would not listen on a TCP socket ({other})"
            ));
        }
    };
    let server = Arc::new(server);
    let shutdown = Arc::new(AtomicBool::new(false));
    let thread = {
        let server = Arc::clone(&server);
        let shutdown = Arc::clone(&shutdown);
        thread::Builder::new()
            .name("aworkit-resident-api".into())
            .spawn(move || accept_loop(server, shutdown, runtime))
            .map_err(|error| format!("the Resident API thread could not start: {error}"))?
    };
    Ok(RunningServer {
        address,
        server,
        shutdown,
        thread: Some(thread),
    })
}

fn accept_loop(
    server: Arc<Server>,
    shutdown: Arc<AtomicBool>,
    runtime: Weak<Mutex<DesktopRuntime>>,
) {
    while !shutdown.load(Ordering::SeqCst) {
        match server.recv_timeout(ACCEPT_POLL) {
            Ok(Some(request)) => serve(request, &runtime),
            Ok(None) => continue,
            Err(error) => {
                if shutdown.load(Ordering::SeqCst) {
                    return;
                }
                eprintln!("aworkit: Resident API listener error: {error}");
                thread::sleep(ACCEPT_POLL);
            }
        }
    }
}

/// Validates and answers exactly one request.
fn serve(mut request: Request, runtime: &Weak<Mutex<DesktopRuntime>>) {
    let method = request.method().clone();
    let url = request.url().to_owned();

    let result = (|| {
        let route = routes::route(&method, &url)?;
        let body = match method {
            Method::Post => {
                require_json(&request)?;
                Some(read_body(&mut request)?)
            }
            _ => None,
        };
        let runtime = runtime
            .upgrade()
            .ok_or_else(|| ApiFailure::internal("the desktop runtime is no longer available"))?;
        routes::handle(&runtime, route, body.as_deref())
    })();

    match result {
        Ok(response) => write(request, response.status, &response.body),
        Err(failure) => write(request, failure.status, &failure.body()),
    }
}

/// Requires `Content-Type: application/json` on a request that carries a body.
fn require_json(request: &Request) -> Result<(), ApiFailure> {
    let is_json = request.headers().iter().any(|header| {
        header.field.equiv("Content-Type")
            && header
                .value
                .as_str()
                .split(';')
                .next()
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"))
    });
    if is_json {
        Ok(())
    } else {
        Err(ApiFailure::unsupported_media_type())
    }
}

/// Reads a request body, refusing anything above [`MAX_BODY_BYTES`].
///
/// The declared length is checked first, then the bytes actually read, so a
/// lying or chunked request is bounded by the same limit.
fn read_body(request: &mut Request) -> Result<Vec<u8>, ApiFailure> {
    if request
        .body_length()
        .is_some_and(|length| length > MAX_BODY_BYTES)
    {
        return Err(ApiFailure::payload_too_large());
    }
    let mut body = Vec::new();
    (&mut *request.as_reader())
        .take((MAX_BODY_BYTES + 1) as u64)
        .read_to_end(&mut body)
        .map_err(|_| ApiFailure::bad_request("the request body could not be read"))?;
    if body.len() > MAX_BODY_BYTES {
        return Err(ApiFailure::payload_too_large());
    }
    Ok(body)
}

/// Writes one JSON answer and closes the connection.
fn write(request: Request, status: u16, body: &serde_json::Value) {
    let text = body.to_string();
    let response = Response::from_string(text)
        .with_status_code(StatusCode(status))
        .with_header(json_content_type())
        .with_header(connection_close());
    let _ = request.respond(response);
}

fn json_content_type() -> Header {
    Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
        .expect("a static Content-Type header is valid")
}

fn connection_close() -> Header {
    Header::from_bytes(&b"Connection"[..], &b"close"[..])
        .expect("a static Connection header is valid")
}
