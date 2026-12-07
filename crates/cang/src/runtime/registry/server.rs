//! The HTTP surface: one request per connection, routes over the store.
//!
//! The router is a pure function over (config, store, request) so every status
//! code, header and body shape is testable without binding a socket; only
//! [`serve`] owns the listener.

use anyhow::Result;
use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::runtime::registry::auth;
use crate::runtime::registry::guide::GUIDE;
use crate::runtime::registry::store::{Catalogue, Registration, Store, clamp_ttl, now_unix_secs};

pub(crate) const DEFAULT_PORT: u16 = 47311;
pub(crate) const DEFAULT_BIND: &str = "127.0.0.1";
const REAP_INTERVAL: Duration = Duration::from_secs(5);
const MAX_BODY_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthMode {
    /// A guest presents the token minted from the daemon's secret.
    Token,
    /// The operator's explicit way to get advisory behaviour: no filtering.
    None,
}

impl AuthMode {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "token" => Some(Self::Token),
            "none" => Some(Self::None),
            _ => None,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Token => "token",
            Self::None => "none",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RegistryConfig {
    pub(crate) bind: IpAddr,
    pub(crate) port: u16,
    pub(crate) ttl_secs: i64,
    pub(crate) auth: AuthMode,
    pub(crate) secret: Vec<u8>,
    /// Required on `register` only when the daemon is bound beyond loopback,
    /// which is the one configuration where another machine can write (ticket 07).
    pub(crate) register_secret: Option<String>,
    /// The address a guest must dial, substituted for an omitted endpoint address.
    pub(crate) dial_addr: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Request {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) query: Vec<(String, String)>,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

impl Request {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub(crate) fn query_value(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Response {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

impl Response {
    fn json(status: u16, body: &impl serde::Serialize) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec()),
        }
    }

    fn text(status: u16, body: &str) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".to_owned(), "text/markdown".to_owned())],
            body: body.as_bytes().to_vec(),
        }
    }

    fn error(status: u16, code: &str, message: &str) -> Self {
        #[derive(serde::Serialize)]
        struct Detail<'a> {
            code: &'a str,
            message: &'a str,
        }
        #[derive(serde::Serialize)]
        struct Body<'a> {
            error: Detail<'a>,
        }
        Self::json(
            status,
            &Body {
                error: Detail { code, message },
            },
        )
    }

    fn with_etag(mut self, generation: u64) -> Self {
        self.headers
            .push(("ETag".to_owned(), format!("\"{generation}\"")));
        self
    }
}

/// Route one request. Pure: no clock of its own (the caller passes `now`), no I/O.
pub(crate) fn route(
    config: &RegistryConfig,
    store: &mut Store,
    request: &Request,
    now: i64,
) -> Response {
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/v1/health") => Response::json(
            200,
            &serde_json::json!({ "generation": store.generation() }),
        ),
        // The address itself answers with the contract, so a client that only
        // knows the daemon's address lands on the guide instead of a 404.
        ("GET", "/v1/guide") | ("GET", "/") | ("GET", "/index.html") => Response::text(200, GUIDE),
        ("GET", "/v1/discover") => discover(config, store, request, now),
        ("PUT", "/v1/register") | ("POST", "/v1/register") => register(config, store, request, now),
        ("DELETE", path) if path.starts_with("/v1/services/") => delete(store, request, path, now),
        (_, "/v1/health" | "/v1/guide" | "/v1/discover" | "/v1/register" | "/" | "/index.html") => {
            Response::error(
                405,
                "method_not_allowed",
                "this route does not answer that method",
            )
        }
        _ => Response::error(404, "not_found", "no such route"),
    }
}

fn discover(config: &RegistryConfig, store: &mut Store, request: &Request, now: i64) -> Response {
    let label = match authenticate(config, request) {
        Ok(label) => label,
        Err(response) => return response,
    };
    let wanted = request.query_value("guest");
    let filter = match (label.as_deref(), wanted) {
        // Unauthenticated (auth = none): the query parameter decides.
        (None, Some(guest)) => Some(guest.to_owned()),
        (None, None) => None,
        // A token proves one label; asking for another is a refusal, not a filter.
        (Some(label), Some(guest)) if guest != label && guest != "*" => {
            return Response::error(
                401,
                "label_mismatch",
                &format!("token for '{label}' cannot ask for '{guest}'"),
            );
        }
        (Some(label), _) => Some(label.to_owned()),
    };

    let catalogue: Catalogue = store.catalogue(filter.as_deref(), now);
    let etag = format!("\"{}\"", catalogue.generation);
    if request.header("If-None-Match").map(str::trim) == Some(etag.as_str()) {
        return Response {
            status: 304,
            headers: vec![("ETag".to_owned(), etag)],
            body: Vec::new(),
        };
    }
    Response::json(200, &catalogue).with_etag(catalogue.generation)
}

fn register(config: &RegistryConfig, store: &mut Store, request: &Request, now: i64) -> Response {
    if let Some(expected) = config.register_secret.as_deref() {
        let presented = request.header("X-Cang-Register-Secret").unwrap_or_default();
        if presented != expected {
            return Response::error(
                401,
                "unauthenticated",
                "this registry requires X-Cang-Register-Secret on register",
            );
        }
    }

    let registration: Registration = match serde_json::from_slice(&request.body) {
        Ok(registration) => registration,
        Err(err) => {
            return Response::error(400, "bad_request", &format!("malformed body: {err}"));
        }
    };
    if registration.name.trim().is_empty() {
        return Response::error(400, "bad_request", "name must not be empty");
    }
    if registration.guest.trim().is_empty() {
        return Response::error(400, "bad_request", "guest must not be empty");
    }
    if registration.endpoints.is_empty() {
        return Response::error(400, "bad_request", "endpoints must not be empty");
    }
    let ttl = match clamp_ttl(registration.ttl_secs) {
        Some(ttl) => ttl,
        None => {
            return Response::error(400, "bad_request", "ttl_secs must be between 5 and 600");
        }
    };
    let reply = store.register(&registration, &config.dial_addr, ttl, now);
    Response::json(200, &reply)
}

fn delete(store: &mut Store, request: &Request, path: &str, now: i64) -> Response {
    let name = path.trim_start_matches("/v1/services/").to_owned();
    if name.is_empty() || name.contains('/') {
        return Response::error(404, "not_found", "no such service");
    }
    let guest = match request.query_value("guest") {
        Some(guest) => guest.to_owned(),
        None => {
            return Response::error(
                400,
                "bad_request",
                "delete needs ?guest=<label> (and ?port=<port> for one endpoint)",
            );
        }
    };
    let port = match request.query_value("port") {
        Some(value) => match value.parse::<u16>() {
            Ok(port) => Some(port),
            Err(_) => return Response::error(400, "bad_request", "port must be a number"),
        },
        None => None,
    };
    match store.delete(&name, &guest, port) {
        removed if removed > 0 => {
            let _ = now;
            Response {
                status: 204,
                headers: Vec::new(),
                body: Vec::new(),
            }
        }
        _ => Response::error(404, "not_found", "no such registration"),
    }
}

/// `Ok(None)` means the caller was not authenticated and the registry is in
/// advisory mode; `Err` carries the response to send instead.
fn authenticate(
    config: &RegistryConfig,
    request: &Request,
) -> std::result::Result<Option<String>, Response> {
    match config.auth {
        AuthMode::None => Ok(None),
        AuthMode::Token => {
            let header = request.header("Authorization").unwrap_or_default();
            let Some(token) = header.strip_prefix("Bearer ") else {
                return Err(Response::error(
                    401,
                    "unauthenticated",
                    "missing bearer token",
                ));
            };
            match auth::verify(&config.secret, token.trim()) {
                Some(label) => Ok(Some(label)),
                None => Err(Response::error(
                    401,
                    "unauthenticated",
                    "unknown or rotated-out token",
                )),
            }
        }
    }
}

/// Serve a listener that is already bound, so the caller can write its status
/// file (with a real port) before any client is answered.
pub(crate) fn serve_bound(listener: TcpListener, config: RegistryConfig) -> Result<()> {
    let store = Arc::new(Mutex::new(Store::default()));
    {
        let store = Arc::clone(&store);
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(REAP_INTERVAL);
                if let Ok(mut store) = store.lock() {
                    store.reap(now_unix_secs());
                }
            }
        });
    }

    tracing::info!(
        target: "cang::registry",
        bind = %listener.local_addr().map(|addr| addr.to_string()).unwrap_or_default(),
        auth = config.auth.as_str(),
        dial_addr = %config.dial_addr,
        default_ttl_secs = config.ttl_secs,
        "registry serving (per-record ttl 5..600)"
    );

    for stream in listener.incoming() {
        let stream = match stream {
            Ok(stream) => stream,
            Err(err) => {
                tracing::warn!(target: "cang::registry", error = %err, "accept failed");
                continue;
            }
        };
        let config = config.clone();
        let store = Arc::clone(&store);
        std::thread::spawn(move || {
            if let Err(err) = handle_connection(stream, &config, store) {
                tracing::debug!(target: "cang::registry", error = %err, "connection ended");
            }
        });
    }
    Ok(())
}

fn handle_connection(
    mut stream: TcpStream,
    config: &RegistryConfig,
    store: Arc<Mutex<Store>>,
) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let request = match read_request(&mut reader) {
        Ok(request) => request,
        Err(err) => {
            let response = Response::error(400, "bad_request", &format!("{err}"));
            write_response(&mut stream, &response)?;
            return Ok(());
        }
    };
    let response = {
        let mut store = store
            .lock()
            .map_err(|_| anyhow::anyhow!("registry store lock poisoned"))?;
        route(config, &mut store, &request, now_unix_secs())
    };
    write_response(&mut stream, &response)
}

fn read_request(reader: &mut impl BufRead) -> Result<Request> {
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        anyhow::bail!("empty request");
    }
    let mut parts = line.trim_end().split(' ');
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or("/").to_owned();
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path.to_owned(), parse_query(query)),
        None => (target, Vec::new()),
    };

    let mut headers = Vec::new();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 {
            break;
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }

    let length = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("Content-Length"))
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    if length > MAX_BODY_BYTES {
        anyhow::bail!("body of {length} bytes exceeds the {MAX_BODY_BYTES}-byte limit");
    }
    let mut body = vec![0u8; length];
    if length > 0 {
        reader.read_exact(&mut body)?;
    }

    Ok(Request {
        method,
        path,
        query,
        headers,
        body,
    })
}

fn parse_query(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((key, value)) => (percent_decode(key), percent_decode(value)),
            None => (percent_decode(pair), String::new()),
        })
        .collect()
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                match u8::from_str_radix(&value[index + 1..index + 3], 16) {
                    Ok(byte) => {
                        out.push(byte);
                        index += 3;
                    }
                    Err(_) => {
                        out.push(bytes[index]);
                        index += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn write_response(stream: &mut TcpStream, response: &Response) -> Result<()> {
    let reason = match response.status {
        200 => "OK",
        204 => "No Content",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Internal Server Error",
    };
    let mut head = format!("HTTP/1.1 {} {reason}\r\n", response.status);
    for (name, value) in &response.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n", response.body.len()));
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(&response.body)?;
    stream.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::registry::store::now_unix_secs;
    use std::io::Read;

    fn config() -> RegistryConfig {
        RegistryConfig {
            bind: "127.0.0.1".parse().expect("ip"),
            port: 0,
            ttl_secs: 30,
            auth: AuthMode::Token,
            secret: b"secret".to_vec(),
            register_secret: None,
            dial_addr: "10.0.0.1".to_owned(),
        }
    }

    fn request(method: &str, target: &str, body: &str) -> Request {
        let (path, query) = match target.split_once('?') {
            Some((path, query)) => (path.to_owned(), parse_query(query)),
            None => (target.to_owned(), Vec::new()),
        };
        Request {
            method: method.to_owned(),
            path,
            query,
            headers: Vec::new(),
            body: body.as_bytes().to_vec(),
        }
    }

    fn authed(mut request: Request, label: &str) -> Request {
        let token = auth::mint(b"secret", label);
        request
            .headers
            .push(("Authorization".to_owned(), format!("Bearer {token}")));
        request
    }

    const REGISTER: &str =
        r#"{"name":"foo","guest":"cang-a","endpoints":[{"port":9000}],"txt":{"v":"1"}}"#;

    #[test]
    fn registering_then_discovering_round_trips_through_the_dialable_address() {
        let mut store = Store::default();
        let now = 1_000;
        let reply = route(
            &config(),
            &mut store,
            &request("PUT", "/v1/register", REGISTER),
            now,
        );
        assert_eq!(reply.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&reply.body).expect("json");
        assert_eq!(body["service"]["endpoints"][0]["addr"], "10.0.0.1");

        let discover = route(
            &config(),
            &mut store,
            &authed(request("GET", "/v1/discover", ""), "cang-a"),
            now,
        );
        assert_eq!(discover.status, 200);
        let etag = discover
            .headers
            .iter()
            .find(|(name, _)| name == "ETag")
            .map(|(_, value)| value.clone())
            .expect("etag");
        assert_eq!(etag, "\"1\"");

        let mut conditional = authed(request("GET", "/v1/discover", ""), "cang-a");
        conditional.headers.push(("If-None-Match".to_owned(), etag));
        assert_eq!(route(&config(), &mut store, &conditional, now).status, 304);
    }

    #[test]
    fn discover_without_a_token_is_refused_when_auth_is_token() {
        let mut store = Store::default();
        let response = route(
            &config(),
            &mut store,
            &request("GET", "/v1/discover", ""),
            1_000,
        );
        assert_eq!(response.status, 401);
        let body: serde_json::Value = serde_json::from_slice(&response.body).expect("json");
        assert_eq!(body["error"]["code"], "unauthenticated");
    }

    #[test]
    fn advisory_mode_serves_the_whole_catalogue() {
        let mut store = Store::default();
        let mut config = config();
        config.auth = AuthMode::None;
        route(
            &config,
            &mut store,
            &request("PUT", "/v1/register", REGISTER),
            1_000,
        );
        let response = route(
            &config,
            &mut store,
            &request("GET", "/v1/discover", ""),
            1_000,
        );
        assert_eq!(response.status, 200);
        let body: serde_json::Value = serde_json::from_slice(&response.body).expect("json");
        assert_eq!(body["services"].as_array().map(Vec::len), Some(1));
    }

    #[test]
    fn a_token_asking_for_another_label_is_a_label_mismatch() {
        let mut store = Store::default();
        let response = route(
            &config(),
            &mut store,
            &authed(request("GET", "/v1/discover?guest=cang-b", ""), "cang-a"),
            1_000,
        );
        assert_eq!(response.status, 401);
        let body: serde_json::Value = serde_json::from_slice(&response.body).expect("json");
        assert_eq!(body["error"]["code"], "label_mismatch");
    }

    #[test]
    fn delete_needs_a_guest_and_reports_a_missing_registration() {
        let mut store = Store::default();
        route(
            &config(),
            &mut store,
            &request("PUT", "/v1/register", REGISTER),
            1_000,
        );
        assert_eq!(
            route(
                &config(),
                &mut store,
                &request("DELETE", "/v1/services/foo", ""),
                1_000
            )
            .status,
            400
        );
        assert_eq!(
            route(
                &config(),
                &mut store,
                &request("DELETE", "/v1/services/foo?guest=cang-a", ""),
                1_000
            )
            .status,
            204
        );
        assert_eq!(
            route(
                &config(),
                &mut store,
                &request("DELETE", "/v1/services/foo?guest=cang-a", ""),
                1_000
            )
            .status,
            404
        );
    }

    #[test]
    fn a_bad_ttl_and_a_bad_body_are_bad_requests() {
        let mut store = Store::default();
        let too_long = r#"{"name":"foo","guest":"cang-a","endpoints":[{"port":1}],"ttl_secs":601}"#;
        assert_eq!(
            route(
                &config(),
                &mut store,
                &request("PUT", "/v1/register", too_long),
                1_000
            )
            .status,
            400
        );
        assert_eq!(
            route(
                &config(),
                &mut store,
                &request("PUT", "/v1/register", "{"),
                1_000
            )
            .status,
            400
        );
    }

    #[test]
    fn the_register_secret_gates_withdrawal_only_when_configured() {
        let mut config = config();
        config.register_secret = Some("letmein".to_owned());
        let mut store = Store::default();
        assert_eq!(
            route(
                &config,
                &mut store,
                &request("PUT", "/v1/register", REGISTER),
                1_000
            )
            .status,
            401
        );
        let mut allowed = request("PUT", "/v1/register", REGISTER);
        allowed
            .headers
            .push(("X-Cang-Register-Secret".to_owned(), "letmein".to_owned()));
        assert_eq!(route(&config, &mut store, &allowed, 1_000).status, 200);
    }

    #[test]
    fn guide_and_health_are_open() {
        let mut store = Store::default();
        assert_eq!(
            route(&config(), &mut store, &request("GET", "/v1/guide", ""), 1).status,
            200
        );
        assert_eq!(
            route(&config(), &mut store, &request("GET", "/v1/health", ""), 1).status,
            200
        );
        assert_eq!(
            route(&config(), &mut store, &request("GET", "/v1/nope", ""), 1).status,
            404
        );
        assert_eq!(
            route(
                &config(),
                &mut store,
                &request("PATCH", "/v1/discover", ""),
                1
            )
            .status,
            405
        );
    }

    #[test]
    fn the_address_itself_serves_the_guide() {
        let mut store = Store::default();
        for path in ["/", "/index.html", "/v1/guide"] {
            let response = route(&config(), &mut store, &request("GET", path, ""), 1);
            assert_eq!(response.status, 200, "{path}");
            assert_eq!(
                response.body,
                GUIDE.as_bytes(),
                "{path} answers different bytes"
            );
            assert!(
                response
                    .headers
                    .iter()
                    .any(|(name, value)| { name == "Content-Type" && value == "text/markdown" }),
                "{path} is not served as markdown"
            );
        }
        // A registered route answers the wrong method with 405, not 404.
        assert_eq!(
            route(&config(), &mut store, &request("PUT", "/", ""), 1).status,
            405
        );
    }

    /// One real socket, one real round trip: the accept loop and the writer are
    /// the only parts the pure router tests cannot reach.
    #[test]
    fn the_listener_answers_a_real_request() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("addr");
        let mut config = config();
        config.auth = AuthMode::None;
        config.dial_addr = "10.0.0.1".to_owned();
        std::thread::spawn(move || {
            let _ = serve_bound(listener, config);
        });

        let mut stream = TcpStream::connect(address).expect("connect");
        let body = REGISTER;
        let request = format!(
            "PUT /v1/register HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).expect("write");
        let mut response = String::new();
        stream.read_to_string(&mut response).expect("read");
        assert!(
            response.starts_with("HTTP/1.1 200 OK"),
            "unexpected response: {response}"
        );
        assert!(response.contains("\"addr\":\"10.0.0.1\""), "{response}");
        let _ = now_unix_secs();
    }
}
