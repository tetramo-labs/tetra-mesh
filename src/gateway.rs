use crate::{
    state::{AccessMode, Id, State, Store},
    t3,
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use http_body_util::{BodyExt, Full, Limited, combinators::UnsyncBoxBody};
use hyper::{
    Method, Request, Response,
    body::{Bytes, Incoming},
    client, header, server,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    convert::Infallible,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    sync::Mutex,
    time::timeout,
};

type Body = UnsyncBoxBody<Bytes, hyper::Error>;
type Sessions = BTreeMap<Id, Session>;
const REVOKE: &str = "/oauth/mcp/revoke";
const REGISTER: &str = "/oauth/mcp/register";
const TOKEN: &str = "/oauth/mcp/token";
const DECISION: &str = "/oauth/mcp/decision";

#[derive(Clone, Serialize, Deserialize)]
struct Session {
    handle: String,
    token: String,
    access: AccessMode,
}

#[derive(Clone)]
pub struct Gateway {
    store: Store,
    pending: Arc<Mutex<BTreeMap<Id, Grant>>>,
    sessions: Arc<Mutex<Sessions>>,
}

enum Grant {
    Pair {
        issued: Instant,
        nonce: String,
        client: Option<String>,
    },
    Exchange {
        issued: Instant,
        code: String,
        access: AccessMode,
    },
}

async fn limited(data: Incoming) -> Result<Bytes> {
    Limited::new(data, 65536)
        .collect()
        .await
        .map(|b| b.to_bytes())
        .map_err(|_| anyhow::anyhow!("invalid OAuth payload"))
}

fn nonce() -> String {
    B64.encode(rand::random::<[u8; 32]>())
}
fn body(data: impl Into<Bytes>) -> Body {
    Full::new(data.into())
        .map_err(|never| match never {})
        .boxed_unsync()
}

async fn upstream(s: &State, mut request: Request<Body>) -> Result<Response<Incoming>> {
    let port = t3::port(s)?;
    let tcp = TcpStream::connect(("127.0.0.1", port)).await?;
    request
        .headers_mut()
        .entry(header::HOST)
        .or_insert(format!("127.0.0.1:{port}").parse()?);
    let (mut client, conn) = client::conn::http1::handshake(TokioIo::new(tcp)).await?;
    tokio::spawn(conn);
    Ok(client.send_request(request).await?)
}

async fn revoke(s: &State, session: &Session) -> Result<()> {
    let data = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("token", &session.token)
        .finish();
    let req = Request::post(REVOKE)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body(data))?;
    let res = timeout(Duration::from_secs(5), upstream(s, req)).await??;
    ensure!(res.status().is_success(), "T3 declined session revocation");
    Ok(())
}

impl Gateway {
    pub fn new(store: Store) -> Result<Self> {
        let sessions = store.optional("sessions.json")?;
        Ok(Self {
            store,
            pending: Default::default(),
            sessions: Arc::new(Mutex::new(sessions)),
        })
    }
    pub async fn paired(&self, id: Id, access: AccessMode) -> bool {
        self.sessions
            .lock()
            .await
            .get(&id)
            .is_some_and(|session| session.access == access)
    }
    pub async fn issue(&self, id: Id) -> String {
        let code = nonce();
        self.pending.lock().await.insert(
            id,
            Grant::Pair {
                issued: Instant::now(),
                nonce: code.clone(),
                client: None,
            },
        );
        code
    }
    pub async fn cleanup(&self, all: bool) -> Result<()> {
        let s = self.store.state()?;
        let mut sessions = self.sessions.lock().await;
        for (id, session) in sessions.clone() {
            if !all
                && s.roster.members.contains_key(&id)
                && s.roster.members.contains_key(&s.id())
                && s.t3_allowed(id)
                && session.access == s.access
            {
                continue;
            }
            revoke(&s, &session).await?;
            sessions.remove(&id);
            self.store.write("sessions.json", &*sessions)?;
        }
        Ok(())
    }

    pub async fn serve(
        &self,
        id: Id,
        stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    ) -> Result<()> {
        let gateway = self.clone();
        let service = service_fn(move |req| {
            let gateway = gateway.clone();
            async move {
                let res = match gateway.forward(id, req).await {
                    Ok(res) => res,
                    Err(_) => Response::builder()
                        .status(403)
                        .body(body("Mesh request refused"))
                        .unwrap(),
                };
                Ok::<_, Infallible>(res)
            }
        });
        server::conn::http1::Builder::new()
            .serve_connection(TokioIo::new(stream), service)
            .await?;
        Ok(())
    }

    async fn forward(&self, id: Id, request: Request<Incoming>) -> Result<Response<Body>> {
        let s = self.store.state()?;
        ensure!(
            s.t3_allowed(id) && s.roster.members.contains_key(&id),
            "untrusted device"
        );
        let (parts, incoming) = request.into_parts();
        let path = parts.uri.path();
        ensure!(
            parts.uri.authority().is_none() && parts.uri.scheme().is_none(),
            "expected a local path"
        );
        let method = parts.method;
        let host = parts
            .headers
            .get(header::HOST)
            .context("missing host")?
            .to_str()?;
        let addr = host.parse::<std::net::SocketAddrV4>()?;
        ensure!(
            *addr.ip() == std::net::Ipv4Addr::LOCALHOST,
            "invalid loopback host"
        );
        let mut req = Request::builder()
            .method(method.clone())
            .uri(parts.uri.clone())
            .header(header::HOST, addr.to_string());
        for (key, value) in &parts.headers {
            if matches!(
                key.as_str(),
                "content-type"
                    | "accept"
                    | "mcp-session-id"
                    | "mcp-protocol-version"
                    | "last-event-id"
                    | "t3-mode-limit"
                    | "t3-sender-thread"
                    | "t3-link-label"
                    | "x-t3-orchestration-protocol"
            ) {
                req = req.header(key, value);
            }
        }
        let payload = match (&method, path) {
            (&Method::GET, "/.well-known/t3/environment") => body(""),
            (&Method::POST, DECISION) => {
                let data = limited(incoming).await?;
                let mut v: Value = serde_json::from_slice(&data)?;
                let mut pending = self.pending.lock().await;
                let Some(Grant::Pair {
                    issued,
                    nonce: expected,
                    client: Some(client),
                }) = pending.get(&id)
                else {
                    anyhow::bail!("no link request")
                };
                ensure!(
                    issued.elapsed() < Duration::from_secs(60)
                        && v["authorization"]["client_id"] == *client
                        && v["decision"]["code"] == *expected
                        && v["decision"]["access"] == s.access.flag(),
                    "invalid grant"
                );
                pending.remove(&id);
                drop(pending);
                v["decision"] =
                    json!({"_tag":"pairing-code","access":s.access,"code":t3::pairing(&s).await?});
                body(serde_json::to_vec(&v)?)
            }
            (&Method::POST, REGISTER) => {
                ensure!(
                    matches!(self.pending.lock().await.get(&id),Some(Grant::Pair{issued,client:None,..}) if issued.elapsed()<Duration::from_secs(60)),
                    "no pending link"
                );
                let data = limited(incoming).await?;
                let registration: Value = serde_json::from_slice(&data)?;
                ensure!(
                    registration["software_id"] == "t3code-peer-link",
                    "expected a T3 peer link"
                );
                body(data)
            }
            (&Method::POST, TOKEN) => {
                let data = limited(incoming).await?;
                let mut pending = self.pending.lock().await;
                let Some(Grant::Exchange {
                    issued,
                    code,
                    access,
                }) = pending.get(&id)
                else {
                    anyhow::bail!("no pending exchange")
                };
                let codes: Vec<_> = url::form_urlencoded::parse(&data)
                    .filter(|(k, _)| k == "code")
                    .map(|(_, v)| v)
                    .collect();
                ensure!(
                    issued.elapsed() < Duration::from_secs(60)
                        && *access == s.access
                        && codes == [code.as_str()],
                    "invalid exchange"
                );
                pending.remove(&id);
                body(data)
            }
            (&Method::POST, REVOKE) => {
                let data = limited(incoming).await?;
                let mut sessions = self.sessions.lock().await;
                if let Some(session) = sessions.get(&id)
                    && url::form_urlencoded::parse(&data)
                        .any(|(k, v)| k == "token" && v == session.handle)
                {
                    revoke(&s, session).await?;
                    sessions.remove(&id);
                    self.store.write("sessions.json", &*sessions)?;
                }
                return Ok(Response::new(body("")));
            }
            (&Method::POST | &Method::GET | &Method::DELETE, "/mcp")
            | (
                &Method::GET,
                "/api/links/thread/stream" | "/api/links/thread/history" | "/api/links/thread/item",
            ) => {
                let sessions = self.sessions.lock().await;
                let session = sessions.get(&id).context("unknown session")?;
                ensure!(
                    session.access == s.access
                        && parts
                            .headers
                            .get(header::AUTHORIZATION)
                            .is_some_and(|h| h == format!("Bearer {}", session.handle).as_str()),
                    "invalid session"
                );
                req = req.header(header::AUTHORIZATION, format!("Bearer {}", session.token));
                incoming.boxed_unsync()
            }
            _ => anyhow::bail!("unsupported route"),
        };
        let res = upstream(&s, req.body(payload)?).await?;
        if !matches!(path, REGISTER | DECISION | TOKEN) || !res.status().is_success() {
            return Ok(res.map(|b| b.boxed_unsync()));
        }
        let (mut parts, data) = res.into_parts();
        let bytes = limited(data).await?;
        let mut v: Value = serde_json::from_slice(&bytes)?;
        if path == REGISTER {
            let mut grants = self.pending.lock().await;
            let Some(Grant::Pair { client, .. }) = grants.get_mut(&id) else {
                anyhow::bail!("link cancelled")
            };
            *client = Some(
                v["client_id"]
                    .as_str()
                    .context("missing peer registration")?
                    .to_owned(),
            );
            return Ok(Response::from_parts(parts, body(bytes)));
        }
        if path == DECISION {
            let redirect = url::Url::parse(v["redirectTo"].as_str().context("no redirect")?)?;
            if let Some((_, code)) = redirect.query_pairs().find(|(k, _)| k == "code") {
                self.pending.lock().await.insert(
                    id,
                    Grant::Exchange {
                        issued: Instant::now(),
                        code: code.into_owned(),
                        access: s.access,
                    },
                );
            }
            return Ok(Response::from_parts(parts, body(bytes)));
        }
        let token = v["access_token"]
            .as_str()
            .context("missing token")?
            .to_owned();
        let session = Session {
            handle: nonce(),
            token,
            access: s.access,
        };
        v["access_token"] = json!(session.handle);
        let mut sessions = self.sessions.lock().await;
        if let Some(old) = sessions.get(&id) {
            revoke(&s, old).await?
        }
        sessions.insert(id, session);
        self.store.write("sessions.json", &*sessions)?;
        parts.headers.remove(header::CONTENT_LENGTH);
        parts.headers.remove(header::TRANSFER_ENCODING);
        Ok(Response::from_parts(parts, body(serde_json::to_vec(&v)?)))
    }
}
