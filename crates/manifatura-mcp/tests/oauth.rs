//! Signing in to a server that asks for OAuth, against a fake one that is both the MCP server and
//! its authorization server: discovery, registration, the browser's return (or a pasted
//! address), the code exchange, and a server that starts with the tokens.
#![cfg(feature = "oauth")]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use manifatura_mcp::oauth::{self, TokenStore, Tokens};
use manifatura_mcp::rmcp::transport::auth::StoredCredentials;
use manifatura_mcp::{McpServer, ServerConfig};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Default)]
struct Seen {
    registered: Vec<Value>,
    token_forms: Vec<HashMap<String, String>>,
    bearers: Vec<String>,
    versions: Vec<String>,
}

struct Request {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

async fn read_request(sock: &mut TcpStream) -> Option<Request> {
    let mut buf = Vec::new();
    let mut chunk = [0; 4096];
    let head_end = loop {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.lines();
    let mut first = lines.next()?.split_whitespace();
    let method = first.next()?.to_owned();
    let path = first.next()?.to_owned();
    let headers: HashMap<String, String> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = buf[head_end..].to_vec();
    while body.len() < len {
        let n = sock.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Some(Request {
        method,
        path,
        headers,
        body,
    })
}

async fn reply(sock: &mut TcpStream, status: &str, extra: &str, body: &str) {
    let head = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n{extra}connection: close\r\n\r\n",
        body.len()
    );
    let _ = sock.write_all(head.as_bytes()).await;
    let _ = sock.write_all(body.as_bytes()).await;
    let _ = sock.shutdown().await;
}

/// The fake server, at `http://127.0.0.1:<port>`: `/mcp` wants the bearer token `t-1`.
async fn start_server() -> (String, Arc<Mutex<Seen>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Seen::default()));
    let (b, s) = (base.clone(), seen.clone());
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (base, seen) = (b.clone(), s.clone());
            tokio::spawn(async move {
                let Some(req) = read_request(&mut sock).await else {
                    return;
                };
                let path = req.path.split('?').next().unwrap_or_default().to_owned();
                match (req.method.as_str(), path.as_str()) {
                    ("GET", p) if p.starts_with("/.well-known/oauth-protected-resource") => {
                        let body = json!({"resource": format!("{base}/mcp"), "authorization_servers": [base]});
                        reply(&mut sock, "200 OK", "", &body.to_string()).await;
                    }
                    ("GET", p)
                        if p.starts_with("/.well-known/oauth-authorization-server")
                            || p.starts_with("/.well-known/openid-configuration") =>
                    {
                        let body = json!({
                            "issuer": base,
                            "authorization_endpoint": format!("{base}/authorize"),
                            "token_endpoint": format!("{base}/token"),
                            "registration_endpoint": format!("{base}/register"),
                            "client_id_metadata_document_supported": true,
                            "response_types_supported": ["code"],
                            "grant_types_supported": ["authorization_code", "refresh_token"],
                            "code_challenge_methods_supported": ["S256"],
                            "scopes_supported": ["read"],
                        });
                        reply(&mut sock, "200 OK", "", &body.to_string()).await;
                    }
                    ("POST", "/register") => {
                        let asked: Value = serde_json::from_slice(&req.body).unwrap();
                        let mut body = asked.clone();
                        body["client_id"] = json!("client-1");
                        seen.lock().unwrap().registered.push(asked);
                        reply(&mut sock, "201 Created", "", &body.to_string()).await;
                    }
                    ("POST", "/token") => {
                        let form: HashMap<String, String> =
                            url_decode(&String::from_utf8_lossy(&req.body));
                        seen.lock().unwrap().token_forms.push(form);
                        let body = json!({"access_token": "t-1", "token_type": "Bearer", "expires_in": 3600, "refresh_token": "r-1", "scope": "read"});
                        reply(&mut sock, "200 OK", "", &body.to_string()).await;
                    }
                    ("POST", "/bare") => {
                        reply(
                            &mut sock,
                            "401 Unauthorized",
                            "",
                            r#"{"error":{"message":"Missing credentials"}}"#,
                        )
                        .await
                    }
                    ("POST", "/mcp") => {
                        let bearer = req
                            .headers
                            .get("authorization")
                            .cloned()
                            .unwrap_or_default();
                        if bearer != "Bearer t-1" {
                            let challenge = format!(
                                "www-authenticate: Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource\"\r\n"
                            );
                            reply(&mut sock, "401 Unauthorized", &challenge, "{}").await;
                            return;
                        }
                        seen.lock().unwrap().bearers.push(bearer);
                        let msg: Value = serde_json::from_slice(&req.body).unwrap();
                        let result = match msg["method"].as_str() {
                            Some("initialize") => {
                                let version = msg["params"]["protocolVersion"].as_str().unwrap();
                                seen.lock().unwrap().versions.push(version.into());
                                if version != "2025-11-25" {
                                    let response = json!({"jsonrpc":"2.0","id":msg["id"],"error":{"code":-32022,"message":"unsupported protocol version","data":{"supported":["2024-11-05","2025-11-25"]}}});
                                    reply(&mut sock, "200 OK", "", &response.to_string()).await;
                                    return;
                                }
                                json!({
                                    "protocolVersion": msg["params"]["protocolVersion"],
                                    "capabilities": {"tools": {}},
                                    "serverInfo": {"name": "fake", "version": "1"},
                                })
                            }
                            Some("tools/list") => {
                                json!({"tools": [{"name": "echo", "description": "Echoes", "inputSchema": {"type": "object"}}]})
                            }
                            _ => {
                                reply(&mut sock, "202 Accepted", "", "").await;
                                return;
                            }
                        };
                        let body = json!({"jsonrpc": "2.0", "id": msg["id"], "result": result});
                        reply(&mut sock, "200 OK", "", &body.to_string()).await;
                    }
                    _ => reply(&mut sock, "404 Not Found", "", "{}").await,
                }
            });
        }
    });
    (base, seen)
}

fn url_decode(form: &str) -> HashMap<String, String> {
    reqwest::Url::parse(&format!("http://x/?{form}"))
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect()
}

fn temp_tokens() -> Tokens {
    let dir = std::env::temp_dir().join(format!(
        "manifatura-mcp-oauth-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    Tokens::new(dir.join("tokens.json"))
}

async fn browse(url: &str) -> String {
    let u = reqwest::Url::parse(url).unwrap();
    let mut sock = TcpStream::connect((u.host_str().unwrap(), u.port().unwrap()))
        .await
        .unwrap();
    let target = format!("{}?{}", u.path(), u.query().unwrap_or_default());
    sock.write_all(format!("GET {target} HTTP/1.1\r\nhost: x\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut out = String::new();
    let _ = sock.read_to_string(&mut out).await;
    out
}

#[tokio::test]
async fn signs_in_and_starts_with_the_tokens() {
    let (base, seen) = start_server().await;
    let mut config = ServerConfig::http(format!("{base}/mcp"));
    config.oauth.redirect_path = Some("/mcp/oauth/return".into());
    let tokens = temp_tokens();

    // Without tokens, the server asks for a sign-in, and says so.
    let e = McpServer::start("fake", config.clone()).await.unwrap_err();
    assert!(e.needs_sign_in(), "{e}");
    let e = McpServer::start_signed_in("fake", config.clone(), &tokens)
        .await
        .unwrap_err();
    assert!(e.needs_sign_in(), "{e}");

    let login = oauth::login("fake", &config, &tokens, "manifatura test")
        .await
        .unwrap();
    let auth = reqwest::Url::parse(login.url()).unwrap();
    let q: HashMap<String, String> = auth.query_pairs().into_owned().collect();
    assert_eq!(auth.path(), "/authorize");
    assert_eq!(q["client_id"], "client-1");
    assert_eq!(q["code_challenge_method"], "S256");
    assert!(q["redirect_uri"].starts_with("http://127.0.0.1:"));
    assert!(q["redirect_uri"].ends_with("/mcp/oauth/return"));
    assert_eq!(
        seen.lock().unwrap().registered[0]["client_name"],
        "manifatura test"
    );

    // The browser comes back with the code.
    let back = format!("{}?code=code-1&state={}", q["redirect_uri"], q["state"]);
    let browser = tokio::spawn(async move {
        assert!(
            browse(&back.replace("/mcp/oauth/return?", "/callback?"))
                .await
                .starts_with("HTTP/1.1 404")
        );
        browse(&back).await
    });
    login.finish().await.unwrap();
    assert!(browser.await.unwrap().starts_with("HTTP/1.1 200"));
    {
        let seen = seen.lock().unwrap();
        let form = &seen.token_forms[0];
        assert_eq!(form["grant_type"], "authorization_code");
        assert_eq!(form["code"], "code-1");
        assert_eq!(form["redirect_uri"], q["redirect_uri"]);
        assert!(!form["code_verifier"].is_empty());
    }
    assert!(tokens.signed_in("fake", &format!("{base}/mcp")));
    assert!(!tokens.signed_in("fake", "https://elsewhere/mcp"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(tokens.path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // With the tokens, it starts.
    let server = McpServer::start_signed_in("fake", config.clone(), &tokens)
        .await
        .unwrap();
    let tools = server.tools().await.unwrap();
    assert_eq!(tools[0].name(), "fake__echo");
    assert_eq!(seen.lock().unwrap().versions, ["2026-07-28", "2025-11-25"]);
    assert!(!seen.lock().unwrap().bearers.is_empty());

    assert!(tokens.remove("fake").await.unwrap());
    assert!(!tokens.remove("fake").await.unwrap());
    assert!(!tokens.signed_in("fake", &format!("{base}/mcp")));
    let _ = std::fs::remove_dir_all(tokens.path().parent().unwrap());
}

#[tokio::test]
async fn a_pasted_address_finishes_the_sign_in() {
    let (base, seen) = start_server().await;
    let mut config = ServerConfig::http(format!("{base}/mcp"));
    config.oauth.redirect_path = Some("/mcp/oauth/return".into());
    config.oauth.client_metadata_url = Some("https://example.org/rho/client.json".into());
    let tokens = temp_tokens();
    let login = oauth::login("fake", &config, &tokens, "manifatura test")
        .await
        .unwrap();
    let q: HashMap<String, String> = reqwest::Url::parse(login.url())
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect();
    let paste = login.paste();
    assert_eq!(q["client_id"], "https://example.org/rho/client.json");
    assert!(seen.lock().unwrap().registered.is_empty());
    assert!(paste.submit("https://example.com/").is_err());
    let other = format!("{}?code=c&state=other", q["redirect_uri"]);
    assert!(paste.submit(&other).is_err());
    let back = format!(" {}?code=code-2&state={}\n", q["redirect_uri"], q["state"]);
    assert!(
        paste
            .submit(&back.replace("/mcp/oauth/return?", "/callback?"))
            .is_err()
    );
    paste.submit(&back).unwrap();
    login.finish().await.unwrap();
    assert_eq!(seen.lock().unwrap().token_forms[0]["code"], "code-2");
    assert!(tokens.signed_in("fake", &format!("{base}/mcp")));
    let _ = std::fs::remove_dir_all(tokens.path().parent().unwrap());
}

#[tokio::test]
async fn bare_http_401_requests_sign_in() {
    let (base, _) = start_server().await;
    let e = McpServer::start("portal", ServerConfig::http(format!("{base}/bare")))
        .await
        .unwrap_err();
    assert!(e.needs_sign_in(), "{e}");
}

#[tokio::test]
async fn oauth_settings_without_a_transport_report_the_missing_url() {
    let err = oauth::login("slack", &ServerConfig::default(), &temp_tokens(), "rho")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("set `url` under [mcp.slack]"));
}

#[tokio::test]
async fn a_command_does_not_sign_in() {
    let e = oauth::login("fs", &ServerConfig::stdio("true"), &temp_tokens(), "x")
        .await
        .unwrap_err();
    assert!(e.to_string().contains("URL"), "{e}");
}

/// Tokens kept where the app likes: here, in memory.
#[derive(Clone, Default)]
struct Kept(Arc<Mutex<HashMap<String, (String, StoredCredentials)>>>);

#[manifatura_agent::async_trait]
impl TokenStore for Kept {
    async fn load(&self, name: &str, url: &str) -> Result<Option<StoredCredentials>, oauth::Error> {
        let kept = self.0.lock().unwrap();
        Ok(kept
            .get(name)
            .filter(|(u, _)| u == url)
            .map(|(_, c)| c.clone()))
    }
    async fn save(
        &self,
        name: &str,
        url: &str,
        credentials: StoredCredentials,
    ) -> Result<(), oauth::Error> {
        self.0
            .lock()
            .unwrap()
            .insert(name.to_owned(), (url.to_owned(), credentials));
        Ok(())
    }
    async fn remove(&self, name: &str) -> Result<bool, oauth::Error> {
        Ok(self.0.lock().unwrap().remove(name).is_some())
    }
}

#[tokio::test]
async fn tokens_can_be_kept_in_a_store_of_the_apps() {
    let (base, _seen) = start_server().await;
    let config = ServerConfig::http(format!("{base}/mcp"));
    let kept = Kept::default();
    let login = oauth::login("fake", &config, &kept, "manifatura test")
        .await
        .unwrap();
    let q: HashMap<String, String> = reqwest::Url::parse(login.url())
        .unwrap()
        .query_pairs()
        .into_owned()
        .collect();
    assert!(q["redirect_uri"].ends_with("/callback"));
    login
        .paste()
        .submit(&format!(
            "{}?code=code-3&state={}",
            q["redirect_uri"], q["state"]
        ))
        .unwrap();
    login.finish().await.unwrap();
    let server = McpServer::start_signed_in("fake", config, &kept)
        .await
        .unwrap();
    assert_eq!(server.tools().await.unwrap()[0].name(), "fake__echo");
    assert!(kept.remove("fake").await.unwrap());
}
