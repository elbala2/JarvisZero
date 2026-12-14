//! Autorización de conectores (OAuth 2.1 como pide MCP): se descubre el servidor de autorización del
//! conector, JarvisZero se registra como cliente (registro dinámico), se abre el navegador con PKCE y
//! un servidor local de un solo uso recoge el código. Los tokens van al llavero y se renuevan solos.

use super::{Connector, http, read_secret, write_secret};
use base64::Engine;
use serde_json::{Value, json};
use sha2::Digest;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::time::{Duration, Instant};

/// Cuánto se espera a que el usuario autorice en el navegador.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn b64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Bytes aleatorios del sistema, en base64url.
pub fn random(n: usize) -> String {
    let mut buf = vec![0u8; n];
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_ok();
    assert!(ok, "no se pudo leer /dev/urandom");
    b64url(&buf)
}

pub fn pkce_challenge(verifier: &str) -> String {
    b64url(&sha2::Sha256::digest(verifier.as_bytes()))
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn dec(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => match u8::from_str_radix(&s[i + 1..i + 3], 16) {
                Ok(v) => {
                    out.push(v);
                    i += 2;
                }
                Err(_) => out.push(b'%'),
            },
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn query_param(query: &str, key: &str) -> Option<String> {
    query
        .split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == key)
        .map(|(_, v)| dec(v))
}

fn origin(url: &str) -> String {
    let rest = url.split_once("://").unwrap_or(("https", url));
    let host = rest.1.split(['/', '?', '#']).next().unwrap_or("");
    format!("{}://{host}", rest.0)
}

fn path_of(url: &str) -> String {
    let after = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let path = after.find('/').map(|i| &after[i..]).unwrap_or("");
    path.split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim_end_matches('/')
        .to_string()
}

/// `resource_metadata="…"` de la cabecera `WWW-Authenticate`.
pub fn resource_metadata_from_header(header: &str) -> Option<String> {
    let i = header.find("resource_metadata=")?;
    let rest = header[i + "resource_metadata=".len()..].trim_start();
    let value = if let Some(r) = rest.strip_prefix('"') {
        r.split('"').next()?
    } else {
        rest.split([',', ' ']).next()?
    };
    value.starts_with("https://").then(|| value.to_string())
}

fn get_json(agent: &ureq::Agent, url: &str) -> Option<Value> {
    agent
        .get(url)
        .set("Accept", "application/json")
        .call()
        .ok()?
        .into_json::<Value>()
        .ok()
        .filter(Value::is_object)
}

/// Dónde se autoriza: metadatos del recurso protegido y del servidor de autorización.
pub fn discover(agent: &ureq::Agent, c: &Connector) -> Result<(Value, Value), String> {
    // 1. El propio servidor MCP dice dónde están sus metadatos al contestar 401.
    let probe = agent
        .post(&c.url)
        .set("Content-Type", "application/json")
        .set("Accept", "application/json, text/event-stream")
        .send_string(&json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion": http::PROTOCOL,"capabilities":{},"clientInfo":{"name":"jarvis-zero","version":"0"}}}).to_string());
    let header = match &probe {
        Err(ureq::Error::Status(_, r)) => r.header("WWW-Authenticate").map(String::from),
        Ok(r) => r.header("WWW-Authenticate").map(String::from),
        Err(_) => None,
    };
    let (o, p) = (origin(&c.url), path_of(&c.url));
    let mut candidates: Vec<String> = header
        .as_deref()
        .and_then(resource_metadata_from_header)
        .into_iter()
        .collect();
    candidates.push(format!("{o}/.well-known/oauth-protected-resource{p}"));
    candidates.push(format!("{o}/.well-known/oauth-protected-resource"));
    let resource = candidates
        .iter()
        .find_map(|u| get_json(agent, u))
        .unwrap_or_else(|| json!({}));
    // 2. El servidor de autorización (o, si no lo dice, el mismo dominio).
    let issuer = resource["authorization_servers"][0]
        .as_str()
        .map(String::from)
        .unwrap_or_else(|| o.clone());
    let (io, ip) = (origin(&issuer), path_of(&issuer));
    let metadata = [
        format!("{io}/.well-known/oauth-authorization-server{ip}"),
        format!("{io}/.well-known/openid-configuration{ip}"),
        format!("{issuer}/.well-known/openid-configuration"),
        format!("{io}/.well-known/oauth-authorization-server"),
    ]
    .iter()
    .find_map(|u| get_json(agent, u))
    // Servidores antiguos sin metadatos: las rutas por defecto de la especificación de 2025-03.
    .unwrap_or_else(|| json!({"authorization_endpoint": format!("{io}/authorize"), "token_endpoint": format!("{io}/token"), "registration_endpoint": format!("{io}/register")}));
    if metadata["authorization_endpoint"].as_str().is_none()
        || metadata["token_endpoint"].as_str().is_none()
    {
        return Err(format!("{} no publica cómo autorizarse", c.title));
    }
    Ok((resource, metadata))
}

/// Registro dinámico de JarvisZero como cliente (RFC 7591).
fn register(agent: &ureq::Agent, metadata: &Value, redirect: &str) -> Result<Value, String> {
    let endpoint = metadata["registration_endpoint"].as_str().ok_or(
        "este servicio no permite registrar clientes nuevos; hace falta configurarlo a mano",
    )?;
    let body = json!({
        "client_name": "JarvisZero",
        "redirect_uris": [redirect],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    let r: Value = agent
        .post(endpoint)
        .set("Content-Type", "application/json")
        .send_string(&body.to_string())
        .map_err(|e| {
            format!(
                "no se pudo registrar JarvisZero en el servicio: {}",
                describe(e)
            )
        })?
        .into_json()
        .map_err(|e| e.to_string())?;
    if r["client_id"].as_str().is_none() {
        return Err("el servicio no devolvió un identificador de cliente".into());
    }
    Ok(r)
}

fn describe(e: ureq::Error) -> String {
    match e {
        ureq::Error::Status(code, r) => format!(
            "{code} {}",
            crate::engine::tail(r.into_string().unwrap_or_default().trim(), 200)
        ),
        other => other.to_string(),
    }
}

fn token_request(
    agent: &ureq::Agent,
    endpoint: &str,
    form: &[(&str, &str)],
) -> Result<Value, String> {
    let r: Value = agent
        .post(endpoint)
        .set("Accept", "application/json")
        .send_form(form)
        .map_err(|e| format!("el servicio rechazó la autorización: {}", describe(e)))?
        .into_json()
        .map_err(|e| e.to_string())?;
    if r["access_token"].as_str().is_none() {
        return Err(format!(
            "el servicio no devolvió un token: {}",
            crate::engine::tail(&r.to_string(), 200)
        ));
    }
    Ok(r)
}

/// Junta lo que se guarda: lo nuevo del token y, si no lo trae, lo anterior (p. ej. el refresh token).
fn merge(previous: &Value, token: &Value) -> Value {
    let mut s = previous.clone();
    s["access_token"] = token["access_token"].clone();
    if let Some(r) = token["refresh_token"].as_str() {
        s["refresh_token"] = r.into();
    }
    s["expires_at"] = token["expires_in"]
        .as_f64()
        .map(|e| json!(now() + e))
        .unwrap_or(Value::Null);
    s
}

/// Primera mitad de la autorización: descubre el servicio, registra el cliente con `redirect` y
/// devuelve la dirección que hay que abrir en un navegador y lo que hace falta para terminar
/// ([`finish`]). Así la vuelta puede llegar a otro sitio (p. ej. a JarvisAgents, desde el móvil).
pub fn begin(c: &Connector, redirect: &str) -> Result<(String, Value), String> {
    let agent = http::agent();
    let (resource, metadata) = discover(&agent, c)?;
    let client = register(&agent, &metadata, redirect)?;
    let client_id = client["client_id"].as_str().unwrap_or_default().to_string();
    let verifier = random(48);
    let state = random(24);
    let resource_id = resource["resource"].as_str().unwrap_or(&c.url).to_string();
    let scopes = resource["scopes_supported"]
        .as_array()
        .or(metadata["scopes_supported"].as_array())
        .map(|s| {
            s.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ")
        });
    let authorize = metadata["authorization_endpoint"].as_str().unwrap_or_default();
    let mut url = format!(
        "{authorize}{}response_type=code&client_id={}&redirect_uri={}&code_challenge={}&code_challenge_method=S256&state={}&resource={}",
        if authorize.contains('?') { "&" } else { "?" },
        enc(&client_id),
        enc(redirect),
        pkce_challenge(&verifier),
        enc(&state),
        enc(&resource_id),
    );
    if let Some(s) = scopes.filter(|s| !s.is_empty()) {
        url.push_str(&format!("&scope={}", enc(&s)));
    }
    let pending = json!({
        "connector": c.name, "state": state, "verifier": verifier, "redirect": redirect,
        "client_id": client_id, "client_secret": client["client_secret"].as_str(),
        "token_endpoint": metadata["token_endpoint"].as_str().unwrap_or_default(),
        "resource": resource_id,
    });
    Ok((url, pending))
}

/// Segunda mitad: cambia el código por el token y lo guarda.
pub fn finish(c: &Connector, pending: &Value, code: &str) -> Result<(), String> {
    if pending["connector"].as_str() != Some(c.name.as_str()) {
        return Err("la autorización no corresponde a este conector".into());
    }
    let s = |k: &str| pending[k].as_str().unwrap_or_default().to_string();
    let (redirect, client_id, verifier, resource, endpoint) = (
        s("redirect"),
        s("client_id"),
        s("verifier"),
        s("resource"),
        s("token_endpoint"),
    );
    let secret = s("client_secret");
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect.as_str()),
        ("client_id", client_id.as_str()),
        ("code_verifier", verifier.as_str()),
        ("resource", resource.as_str()),
    ];
    if !secret.is_empty() {
        form.push(("client_secret", secret.as_str()));
    }
    let token = token_request(&http::agent(), &endpoint, &form)?;
    let saved = merge(
        &json!({"client_id": client_id, "client_secret": if secret.is_empty() { Value::Null } else { secret.clone().into() },
                "token_endpoint": endpoint, "resource": resource}),
        &token,
    );
    write_secret(&c.name, &saved).map_err(|e| e.to_string())
}

/// Abre el navegador de este equipo para autorizar y espera la vuelta (como mucho cinco minutos).
pub fn login(c: &Connector) -> Result<(), String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("no se pudo abrir el puerto local: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let (url, pending) = begin(c, &format!("http://127.0.0.1:{port}/callback"))?;
    let opened = std::process::Command::new("xdg-open")
        .arg(&url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_ok();
    if !opened {
        eprintln!("Abre esta dirección para autorizar {}:\n{url}", c.title);
    }
    let code = wait_for_code(&listener, pending["state"].as_str().unwrap_or_default())?;
    finish(c, &pending, &code)
}

/// Servidor local de un solo uso: espera la redirección del navegador con el código.
fn wait_for_code(listener: &TcpListener, state: &str) -> Result<String, String> {
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let limit = Instant::now() + LOGIN_TIMEOUT;
    loop {
        if Instant::now() > limit {
            return Err("no se completó la autorización en cinco minutos".into());
        }
        let (stream, _) = match listener.accept() {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
            Err(e) => return Err(e.to_string()),
        };
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let mut first = String::new();
        if BufReader::new(&stream).read_line(&mut first).is_err() {
            continue;
        }
        // «GET /callback?code=…&state=… HTTP/1.1»
        let target = first.split_whitespace().nth(1).unwrap_or("");
        let Some(query) = target.strip_prefix("/callback?") else {
            reply(&stream, 404, "No es aquí.");
            continue;
        };
        if query_param(query, "state").as_deref() != Some(state) {
            reply(
                &stream,
                400,
                "La respuesta no corresponde a esta autorización.",
            );
            continue;
        }
        if let Some(err) = query_param(query, "error") {
            let why = query_param(query, "error_description").unwrap_or(err);
            reply(
                &stream,
                200,
                "No se ha autorizado. Puedes cerrar esta pestaña.",
            );
            return Err(format!("no se ha autorizado: {why}"));
        }
        match query_param(query, "code") {
            Some(code) if !code.is_empty() => {
                reply(
                    &stream,
                    200,
                    "Listo: ya puedes cerrar esta pestaña y volver a Jarvis.",
                );
                return Ok(code);
            }
            _ => reply(&stream, 400, "Falta el código de autorización."),
        }
    }
}

fn reply(mut stream: &std::net::TcpStream, status: u16, text: &str) {
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>JarvisZero</title><body style=\"font-family:sans-serif;background:#1c1917;color:#f5f5f4;display:grid;place-items:center;height:100vh;margin:0\"><p style=\"font-size:1.3rem\">{text}</p>"
    );
    let _ = write!(
        stream,
        "HTTP/1.1 {status} OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// El token que hay que usar ahora (renovado si está a punto de caducar), o ninguno si no hay
/// autorización guardada (hay servicios que no la piden).
pub fn access_token(c: &Connector) -> Result<Option<String>, String> {
    let Some(saved) = read_secret(&c.name) else {
        return Ok(None);
    };
    let expired = saved["expires_at"]
        .as_f64()
        .is_some_and(|t| t < now() + 60.0);
    if expired
        && saved["refresh_token"].is_string()
        && let Ok(Some(t)) = refresh(c)
    {
        return Ok(Some(t));
    }
    Ok(saved["access_token"].as_str().map(String::from))
}

/// Renueva con el refresh token. `None` si no se puede (hay que volver a autorizar).
pub fn refresh(c: &Connector) -> Result<Option<String>, String> {
    let Some(saved) = read_secret(&c.name) else {
        return Ok(None);
    };
    let (Some(endpoint), Some(refresh_token), Some(client_id)) = (
        saved["token_endpoint"].as_str(),
        saved["refresh_token"].as_str(),
        saved["client_id"].as_str(),
    ) else {
        return Ok(None);
    };
    let mut form = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", client_id),
    ];
    if let Some(r) = saved["resource"].as_str() {
        form.push(("resource", r));
    }
    if let Some(s) = saved["client_secret"].as_str() {
        form.push(("client_secret", s));
    }
    let token = match token_request(&http::agent(), endpoint, &form) {
        Ok(t) => t,
        Err(_) => return Ok(None),
    };
    let updated = merge(&saved, &token);
    write_secret(&c.name, &updated).map_err(|e| e.to_string())?;
    Ok(updated["access_token"].as_str().map(String::from))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_como_la_especificacion() {
        // Ejemplo del RFC 7636, apéndice B.
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        assert_eq!(random(32).len(), 43);
        assert_ne!(random(16), random(16));
    }

    #[test]
    fn lee_la_cabecera_y_las_direcciones() {
        let h = r#"Bearer error="invalid_token", resource_metadata="https://mcp.x.com/.well-known/oauth-protected-resource/mcp""#;
        assert_eq!(
            resource_metadata_from_header(h).unwrap(),
            "https://mcp.x.com/.well-known/oauth-protected-resource/mcp"
        );
        assert!(resource_metadata_from_header("Bearer realm=\"x\"").is_none());
        assert_eq!(
            origin("https://mcp.linear.app/mcp?x=1"),
            "https://mcp.linear.app"
        );
        assert_eq!(path_of("https://mcp.linear.app/mcp/"), "/mcp");
        assert_eq!(path_of("https://mcp.stripe.com"), "");
        assert_eq!(
            query_param("code=a%2Fb+c&state=xyz", "code").unwrap(),
            "a/b c"
        );
        assert_eq!(
            enc("http://127.0.0.1:5/cb"),
            "http%3A%2F%2F127.0.0.1%3A5%2Fcb"
        );
    }

    #[test]
    fn al_renovar_se_conserva_lo_anterior() {
        let prev = json!({"client_id": "c", "refresh_token": "r1", "access_token": "a1"});
        let s = merge(&prev, &json!({"access_token": "a2", "expires_in": 3600}));
        assert_eq!(
            (
                s["access_token"].as_str(),
                s["refresh_token"].as_str(),
                s["client_id"].as_str()
            ),
            (Some("a2"), Some("r1"), Some("c"))
        );
        assert!(s["expires_at"].as_f64().unwrap() > now());
    }
}
