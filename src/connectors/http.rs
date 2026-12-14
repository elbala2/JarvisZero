//! Cliente MCP por HTTP («Streamable HTTP»): cada petición JSON-RPC es un POST, y la respuesta llega
//! como JSON o como eventos (SSE). Lleva la autorización del llavero y la renueva si caduca.

use super::{Connector, oauth};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read};
use std::time::Duration;

pub const PROTOCOL: &str = "2025-06-18";

#[derive(Debug)]
pub enum Error {
    /// Falta la autorización o ya no vale: hay que volver a autorizar en el navegador.
    Unauthorized,
    Other(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Unauthorized => write!(f, "necesita autorización"),
            Error::Other(e) => write!(f, "{e}"),
        }
    }
}

pub fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(120))
        .user_agent(concat!("jarvis-zero/", env!("CARGO_PKG_VERSION")))
        .build()
}

pub struct Client {
    connector: Connector,
    agent: ureq::Agent,
    token: Option<String>,
    session: Option<String>,
    protocol: String,
    next_id: i64,
    /// Ya se intentó renovar la autorización en esta conexión (para no entrar en bucle).
    refreshed: bool,
}

impl Client {
    /// Abre la sesión MCP (`initialize`). Si caducó la autorización, la renueva antes.
    pub fn open(c: &Connector) -> Result<Client, Error> {
        let token = oauth::access_token(c).map_err(Error::Other)?;
        let mut client = Client {
            connector: c.clone(),
            agent: agent(),
            token,
            session: None,
            protocol: PROTOCOL.into(),
            next_id: 1,
            refreshed: false,
        };
        let init = client.request(
            "initialize",
            json!({"protocolVersion": PROTOCOL, "capabilities": {}, "clientInfo": {"name": "jarvis-zero", "version": env!("CARGO_PKG_VERSION")}}),
        )?;
        if let Some(v) = init["protocolVersion"].as_str() {
            client.protocol = v.into();
        }
        client.notify("notifications/initialized");
        Ok(client)
    }

    pub fn list_tools(&mut self) -> Result<Vec<Value>, Error> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        // Con tope, por si un servidor devuelve siempre el mismo cursor.
        for _ in 0..20 {
            let params = cursor
                .as_ref()
                .map(|c| json!({"cursor": c}))
                .unwrap_or_else(|| json!({}));
            let r = self.request("tools/list", params)?;
            tools.extend(r["tools"].as_array().cloned().unwrap_or_default());
            match r["nextCursor"].as_str() {
                Some(c) if !c.is_empty() => cursor = Some(c.into()),
                _ => break,
            }
        }
        Ok(tools)
    }

    pub fn call_tool(&mut self, name: &str, arguments: &Value) -> Result<Value, Error> {
        self.request("tools/call", json!({"name": name, "arguments": arguments}))
    }

    #[allow(clippy::result_large_err)] // el error de ureq es grande, pero se consume enseguida
    fn post(&self, body: &Value) -> Result<ureq::Response, ureq::Error> {
        let mut req = self
            .agent
            .post(&self.connector.url)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json, text/event-stream")
            .set("MCP-Protocol-Version", &self.protocol);
        if let Some(t) = &self.token {
            req = req.set("Authorization", &format!("Bearer {t}"));
        }
        if let Some(s) = &self.session {
            req = req.set("Mcp-Session-Id", s);
        }
        req.send_string(&body.to_string())
    }

    fn notify(&self, method: &str) {
        let _ = self.post(&json!({"jsonrpc": "2.0", "method": method}));
    }

    pub fn request(&mut self, method: &str, params: Value) -> Result<Value, Error> {
        let id = self.next_id;
        self.next_id += 1;
        let body = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let response = match self.post(&body) {
            Ok(r) => r,
            Err(ureq::Error::Status(401, _)) => {
                // Una vez por conexión: renovar con el refresh token y repetir.
                if !self.refreshed && self.token.is_some() {
                    self.refreshed = true;
                    if let Ok(Some(t)) = oauth::refresh(&self.connector) {
                        self.token = Some(t);
                        return self.request(method, params);
                    }
                }
                return Err(Error::Unauthorized);
            }
            Err(ureq::Error::Status(403, _)) if self.token.is_none() => {
                return Err(Error::Unauthorized);
            }
            Err(ureq::Error::Status(code, r)) => {
                let text = r.into_string().unwrap_or_default();
                return Err(Error::Other(format!(
                    "el servidor respondió {code}: {}",
                    crate::engine::tail(text.trim(), 200)
                )));
            }
            Err(e) => {
                return Err(Error::Other(format!(
                    "sin conexión con {}: {e}",
                    self.connector.title
                )));
            }
        };
        if let Some(s) = response.header("Mcp-Session-Id") {
            self.session = Some(s.to_string());
        }
        let is_stream = response
            .header("Content-Type")
            .is_some_and(|t| t.contains("text/event-stream"));
        let message = if is_stream {
            read_sse(response.into_reader(), id)
        } else {
            let mut text = String::new();
            response
                .into_reader()
                .take(32 << 20)
                .read_to_string(&mut text)
                .map_err(|e| Error::Other(e.to_string()))?;
            pick(
                &serde_json::from_str::<Value>(&text).unwrap_or_default(),
                id,
            )
        }
        .ok_or_else(|| {
            Error::Other(format!(
                "{} no ha contestado a «{method}»",
                self.connector.title
            ))
        })?;
        if let Some(e) = message.get("error") {
            return Err(Error::Other(
                e["message"]
                    .as_str()
                    .unwrap_or("error del conector")
                    .to_string(),
            ));
        }
        Ok(message["result"].clone())
    }
}

/// La respuesta con ese `id` (el cuerpo puede ser un mensaje o una lista de mensajes).
fn pick(v: &Value, id: i64) -> Option<Value> {
    match v {
        Value::Array(items) => items.iter().find_map(|m| pick(m, id)),
        m if m["id"] == id && (m.get("result").is_some() || m.get("error").is_some()) => {
            Some(m.clone())
        }
        _ => None,
    }
}

/// Lee eventos SSE hasta encontrar la respuesta (antes pueden llegar avisos o peticiones del servidor).
pub fn read_sse(reader: impl Read, id: i64) -> Option<Value> {
    let mut data = String::new();
    for line in BufReader::new(reader.take(32 << 20)).lines() {
        let line = line.ok()?;
        if let Some(rest) = line.strip_prefix("data:") {
            data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
            data.push('\n');
        } else if line.is_empty() && !data.is_empty() {
            if let Some(m) = serde_json::from_str::<Value>(data.trim())
                .ok()
                .and_then(|v| pick(&v, id))
            {
                return Some(m);
            }
            data.clear();
        }
    }
    serde_json::from_str::<Value>(data.trim())
        .ok()
        .and_then(|v| pick(&v, id))
}

// ─────────────────────────── Registro oficial ───────────────────────────

/// Convierte un nombre del registro («app.linear/linear», «com.notion/mcp») en uno de conector.
pub fn registry_slug(name: &str) -> String {
    let (domain, last) = name.rsplit_once('/').unwrap_or(("", name));
    let generic = |p: &str| {
        matches!(
            p,
            "com"
                | "io"
                | "app"
                | "ai"
                | "dev"
                | "co"
                | "org"
                | "net"
                | "mcp"
                | "server"
                | "mcp-server"
                | "github"
        )
    };
    let base = if generic(last) || last.is_empty() {
        domain.split('.').rfind(|p| !generic(p)).unwrap_or(last)
    } else {
        last
    };
    let s: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let s: String = s
        .trim_matches('-')
        .replace("--", "-")
        .chars()
        .take(40)
        .collect();
    if s.is_empty() { "conector".into() } else { s }
}

/// Los del registro que se pueden conectar con un clic: remotos por HTTP, sin claves obligatorias
/// en las cabeceras ni plantillas en la dirección. Sin repetidos.
pub fn parse_registry(body: &Value) -> Vec<Value> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for item in body["servers"].as_array().into_iter().flatten() {
        let s = &item["server"];
        let Some(id) = s["name"].as_str() else {
            continue;
        };
        let remote = s["remotes"].as_array().into_iter().flatten().find(|r| {
            let url = r["url"].as_str().unwrap_or("");
            let needs_key = r["headers"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|h| h["isRequired"] == true);
            url.starts_with("https://")
                && !url.contains('{')
                && !needs_key
                && r["type"] == "streamable-http"
        });
        let Some(remote) = remote else { continue };
        if !seen.insert(id.to_string()) {
            continue;
        }
        let slug = registry_slug(id);
        let title = s["title"]
            .as_str()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(String::from)
            .unwrap_or_else(|| {
                let mut c = slug.chars();
                c.next()
                    .map(|f| f.to_uppercase().collect::<String>() + c.as_str())
                    .unwrap_or_default()
            });
        let icon = s["icons"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|i| i["src"].as_str())
            .find(|u| u.starts_with("https://"));
        out.push(json!({"id": id, "name": slug, "title": title, "description": s["description"].as_str().unwrap_or(""), "url": remote["url"], "icon": icon}));
    }
    out
}

pub fn search(query: &str) -> Result<Vec<Value>, String> {
    let q = query.trim();
    if q.is_empty() || q.len() > 100 {
        return Ok(Vec::new());
    }
    let body: Value = agent()
        .get("https://registry.modelcontextprotocol.io/v0/servers")
        .query("search", q)
        .query("version", "latest")
        .query("limit", "100")
        .call()
        .map_err(|e| format!("no se pudo consultar el registro de MCP: {e}"))?
        .into_json()
        .map_err(|e| format!("respuesta no válida del registro: {e}"))?;
    Ok(parse_registry(&body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn la_respuesta_por_eventos_se_encuentra_entre_avisos() {
        let stream = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\n\
                      data: {\"jsonrpc\":\"2.0\",\"id\":7,\ndata: \"result\":{\"ok\":true}}\n\n";
        // Las líneas `data:` de un mismo evento se unen.
        assert_eq!(
            read_sse(stream.as_bytes(), 7).unwrap()["result"]["ok"],
            true
        );
        assert!(read_sse(stream.as_bytes(), 8).is_none());
        assert_eq!(
            pick(
                &json!([{"id": 1, "result": 1}, {"id": 2, "error": {"message": "no"}}]),
                2
            )
            .unwrap()["error"]["message"],
            "no"
        );
    }

    #[test]
    fn nombres_del_registro() {
        assert_eq!(registry_slug("app.linear/linear"), "linear");
        assert_eq!(registry_slug("com.notion/mcp"), "notion");
        assert_eq!(registry_slug("com.figma.mcp/mcp"), "figma");
        assert_eq!(registry_slug("x/Hola Mundo!"), "hola-mundo");
    }

    #[test]
    fn el_registro_solo_da_los_de_un_clic() {
        let body = json!({"servers": [
            {"server": {"name": "app.linear/linear", "title": "Linear", "remotes": [{"type": "streamable-http", "url": "https://mcp.linear.app/mcp"}]}},
            {"server": {"name": "app.linear/linear", "remotes": [{"type": "streamable-http", "url": "https://mcp.linear.app/mcp"}]}},
            {"server": {"name": "a/sse", "remotes": [{"type": "sse", "url": "https://a/sse"}]}},
            {"server": {"name": "com.paypal/mcp", "remotes": [{"type": "streamable-http", "url": "https://p/mcp", "headers": [{"isRequired": true}]}]}},
            {"server": {"name": "b/tpl", "remotes": [{"type": "streamable-http", "url": "https://{tenant}/mcp"}]}},
        ]});
        let v = parse_registry(&body);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0]["name"], "linear");
    }
}
