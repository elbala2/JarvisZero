//! Conectores (servidores MCP remotos) comunes a todos los modelos.
//!
//! Los programas de debajo no ven cada conector por separado: ven uno solo, el puente
//! (`jarvis-zero mcp`, [`bridge`]), que se conecta a cada servicio con la autorización del usuario y
//! ofrece sus herramientas como `<conector>__<herramienta>`. Así se autoriza una vez y vale para
//! Claude, Codex, Antigravity y OpenCode por igual.
//!
//! - La lista está en `~/.config/jarvis-zero/connectors.json`.
//! - La autorización (OAuth) de cada uno se guarda en el llavero (`secret-tool`, servicio
//!   `jarvis-zero`, atributo `connector`), nunca en un archivo.
//! - `jarvis-zero connectors …` los gestiona (lo usa la ventana de ajustes de Jarvis con `--json`).

pub mod bridge;
pub mod http;
pub mod oauth;
pub mod present;
pub mod shared;

use serde_json::{Value, json};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// Nombre del servidor del puente en cada programa. Sus herramientas se llaman
/// `mcp__conectores__<conector>__<herramienta>` en Claude, `conectores_…` en OpenCode, etc.
pub const SERVER: &str = "conectores";

#[derive(Clone, Debug, PartialEq)]
pub struct Connector {
    pub name: String,
    pub url: String,
    pub title: String,
}

pub fn store_path() -> PathBuf {
    crate::config::config_path().with_file_name("connectors.json")
}

pub fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 40
        && n.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        && !n.contains("__")
        && n != bridge::DEVICE
}

pub fn parse_store(text: &str) -> Vec<Connector> {
    let v: Value = serde_json::from_str(text).unwrap_or_default();
    v["connectors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let name = c["name"].as_str()?.to_string();
            let url = c["url"].as_str()?.to_string();
            (valid_name(&name) && url.starts_with("https://")).then(|| Connector {
                title: c["title"]
                    .as_str()
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or(&name)
                    .to_string(),
                name,
                url,
            })
        })
        .collect()
}

pub fn load() -> Vec<Connector> {
    parse_store(&std::fs::read_to_string(store_path()).unwrap_or_default())
}

fn save(list: &[Connector]) -> std::io::Result<()> {
    let path = store_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let v = json!({"connectors": list.iter().map(|c| json!({"name": c.name, "url": c.url, "title": c.title})).collect::<Vec<_>>()});
    // Se escribe aparte y se renombra: si se corta a medias, la lista anterior sigue entera.
    let tmp = path.with_extension("json.tmp");
    std::fs::write(
        &tmp,
        serde_json::to_string_pretty(&v).unwrap_or_default() + "\n",
    )?;
    std::fs::rename(tmp, path)
}

// ─────────────────────────── Llavero ───────────────────────────

const ATTRS: [&str; 2] = ["service", "jarvis-zero"];

/// Con `JARVIS_ZERO_SECRETS_DIR`, las autorizaciones van a archivos 0600 de esa carpeta en vez de al
/// llavero (servidores sin llavero, o un JarvisZero por usuario bajo JarvisAgents).
fn secrets_file(name: &str) -> Option<PathBuf> {
    let dir = std::env::var("JARVIS_ZERO_SECRETS_DIR")
        .ok()
        .filter(|d| !d.is_empty())?;
    Some(PathBuf::from(dir).join(format!("connector-{name}.json")))
}

/// La autorización guardada de un conector (tokens, cliente registrado y dónde renovarla).
pub fn read_secret(name: &str) -> Option<Value> {
    if let Some(path) = secrets_file(name) {
        return std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .filter(Value::is_object);
    }
    let out = Command::new("secret-tool")
        .args(["lookup", ATTRS[0], ATTRS[1], "connector", name])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice::<Value>(&out.stdout)
        .ok()
        .filter(Value::is_object)
}

/// Guarda la autorización. Va por la entrada estándar, no en la orden (no sale en `ps`).
pub fn write_secret(name: &str, secret: &Value) -> std::io::Result<()> {
    if let Some(path) = secrets_file(name) {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("tmp");
        let mut f = std::fs::OpenOptions::new();
        f.write(true).create(true).truncate(true);
        std::os::unix::fs::OpenOptionsExt::mode(&mut f, 0o600);
        f.open(&tmp)?.write_all(secret.to_string().as_bytes())?;
        return std::fs::rename(tmp, path);
    }
    let mut child = Command::new("secret-tool")
        .args([
            "store",
            &format!("--label=JarvisZero: conector {name}"),
            ATTRS[0],
            ATTRS[1],
            "connector",
            name,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(secret.to_string().as_bytes())?;
    let out = child.wait_with_output()?;
    if out.status.success() {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "no se pudo guardar en el llavero: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

pub fn clear_secret(name: &str) {
    if let Some(path) = secrets_file(name) {
        let _ = std::fs::remove_file(path);
        return;
    }
    let _ = Command::new("secret-tool")
        .args(["clear", ATTRS[0], ATTRS[1], "connector", name])
        .stdin(Stdio::null())
        .status();
}

// ─────────────────────────── Estado ───────────────────────────

/// Cómo está un conector: se conecta de verdad y pide su lista de herramientas.
pub fn check(c: &Connector) -> Value {
    match http::Client::open(c) {
        Ok(mut client) => match client.list_tools() {
            Ok(tools) => json!({"estado": "conectado", "herramientas": tools.len(),
                "nombres": tools.iter().filter_map(|t| t["name"].as_str()).take(40).collect::<Vec<_>>()}),
            Err(http::Error::Unauthorized) => json!({"estado": "autorizar"}),
            Err(e) => json!({"estado": "error", "error": e.to_string()}),
        },
        Err(http::Error::Unauthorized) => json!({"estado": "autorizar"}),
        Err(e) => json!({"estado": "error", "error": e.to_string()}),
    }
}

fn row(c: &Connector, live: bool) -> Value {
    let mut v = json!({"name": c.name, "url": c.url, "title": c.title, "autorizado": read_secret(&c.name).is_some()});
    if live {
        let state = check(c);
        v["estado"] = state["estado"].clone();
        for k in ["error", "herramientas", "nombres"] {
            if let Some(e) = state.get(k) {
                v[k] = e.clone();
            }
        }
    }
    v
}

// ─────────────────────────── Órdenes ───────────────────────────

const HELP: &str = "Uso: jarvis-zero connectors <orden> [--json]
  list [--check]                  Los conectores (con --check, se prueba cada uno)
  add <nombre> <url> [--title T]  Añade uno y, si lo pide, abre el navegador para autorizarlo
  login <nombre>                  Vuelve a autorizarlo en el navegador
  authorize <nombre> --redirect U Empieza a autorizarlo con vuelta a U (da la dirección y lo pendiente)
  complete <nombre>               Termina la autorización: lee el JSON pendiente y el código por la entrada
  logout <nombre>                 Borra su autorización del llavero
  remove <nombre>                 Lo quita (y su autorización)
  search <texto>                  Busca en el registro oficial de MCP";

/// `jarvis-zero connectors …`. Con `--json` contesta siempre un objeto con `ok` (y `error`).
pub fn command(args: &[String]) -> i32 {
    let as_json = args.iter().any(|a| a == "--json");
    let flag = |f: &str| {
        args.iter()
            .position(|a| a == f)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    let positional: Vec<&String> = {
        let mut out = Vec::new();
        let mut skip = false;
        for a in args {
            if skip {
                skip = false;
            } else if a == "--title" || a == "--redirect" {
                skip = true;
            } else if !a.starts_with("--") {
                out.push(a);
            }
        }
        out
    };
    let arg = |i: usize| positional.get(i).map(|s| s.as_str()).unwrap_or("");
    let result: Result<Value, String> = match arg(0) {
        "list" => {
            let live = args.iter().any(|a| a == "--check");
            let list = load();
            // Se prueban a la vez: cada uno puede tardar unos segundos.
            let rows: Vec<Value> = std::thread::scope(|s| {
                let handles: Vec<_> = list.iter().map(|c| s.spawn(move || row(c, live))).collect();
                handles.into_iter().filter_map(|h| h.join().ok()).collect()
            });
            Ok(json!({"connectors": rows}))
        }
        "add" => add(
            arg(1),
            arg(2),
            flag("--title").as_deref().unwrap_or(""),
            !args.iter().any(|a| a == "--no-login"),
        ),
        "authorize" => {
            let redirect = flag("--redirect").unwrap_or_default();
            if !(redirect.starts_with("https://") || redirect.starts_with("http://127.0.0.1")
                || redirect.starts_with("http://localhost"))
            {
                Err("la dirección de vuelta debe ser https://".into())
            } else {
                find(arg(1)).and_then(|c| oauth::begin(&c, &redirect))
                    .map(|(url, pending)| json!({"url": url, "pending": pending}))
            }
        }
        "complete" => {
            let mut input = String::new();
            let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut input);
            let v: Value = serde_json::from_str(&input).unwrap_or_default();
            find(arg(1)).and_then(|c| {
                oauth::finish(&c, &v["pending"], v["code"].as_str().unwrap_or_default())
                    .map(|_| json!({}))
            })
        }
        "login" => find(arg(1)).and_then(|c| oauth::login(&c).map(|_| json!({}))),
        "logout" => find(arg(1)).map(|c| {
            clear_secret(&c.name);
            json!({})
        }),
        "remove" => remove(arg(1)),
        "search" => crate::connectors::http::search(arg(1)).map(|r| json!({"results": r})),
        _ => {
            if !as_json {
                println!("{HELP}");
            }
            Err("orden desconocida".into())
        }
    };
    match (result, as_json) {
        (Ok(mut v), true) => {
            v["ok"] = true.into();
            println!("{v}");
            0
        }
        (Err(e), true) => {
            println!("{}", json!({"ok": false, "error": e}));
            1
        }
        (Ok(v), false) => {
            if let Some(rows) = v["connectors"].as_array() {
                for r in rows {
                    let state = r["estado"].as_str().unwrap_or(if r["autorizado"] == true {
                        "autorizado"
                    } else {
                        "sin autorizar"
                    });
                    println!(
                        "{:<20} {:<12} {}",
                        r["name"].as_str().unwrap_or(""),
                        state,
                        r["url"].as_str().unwrap_or("")
                    );
                }
            } else if let Some(rows) = v["results"].as_array() {
                for r in rows {
                    println!(
                        "{:<24} {}",
                        r["name"].as_str().unwrap_or(""),
                        r["url"].as_str().unwrap_or("")
                    );
                }
            } else {
                println!("Hecho.");
            }
            0
        }
        (Err(e), false) => {
            if e != "orden desconocida" {
                eprintln!("jarvis-zero: {e}");
            }
            1
        }
    }
}

fn find(name: &str) -> Result<Connector, String> {
    load()
        .into_iter()
        .find(|c| c.name == name)
        .ok_or_else(|| format!("no hay ningún conector «{name}»"))
}

fn add(name: &str, url: &str, title: &str, login: bool) -> Result<Value, String> {
    if !valid_name(name) {
        return Err("nombre no válido: minúsculas, números, «-» o «_» (sin «__»), hasta 40".into());
    }
    if !url.starts_with("https://") || url.contains(char::is_whitespace) {
        return Err("la dirección debe empezar por https://".into());
    }
    let mut list = load();
    if list.iter().any(|c| c.name == name) {
        return Err(format!("ya hay un conector «{name}»"));
    }
    let c = Connector {
        name: name.into(),
        url: url.into(),
        title: if title.trim().is_empty() {
            name.into()
        } else {
            title.trim().into()
        },
    };
    list.push(c.clone());
    save(&list).map_err(|e| e.to_string())?;
    // Si pide autorización, se abre el navegador ya. Si falla, queda añadido y se puede reintentar.
    match check(&c)["estado"].as_str() {
        Some("autorizar") if login => oauth::login(&c).map(|_| json!({"autorizado": true})),
        Some("autorizar") => Ok(json!({"autorizado": false, "estado": "autorizar"})),
        Some("conectado") => Ok(json!({"autorizado": false})),
        _ => Ok(json!({"aviso": "añadido, pero ahora no responde"})),
    }
}

fn remove(name: &str) -> Result<Value, String> {
    let mut list = load();
    let before = list.len();
    list.retain(|c| c.name != name);
    if list.len() == before {
        return Err(format!("no hay ningún conector «{name}»"));
    }
    save(&list).map_err(|e| e.to_string())?;
    clear_secret(name);
    Ok(json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn la_lista_descarta_lo_que_no_vale() {
        let list = parse_store(
            r#"{"connectors":[
            {"name":"notion","url":"https://mcp.notion.com/mcp","title":"Notion"},
            {"name":"sin-https","url":"http://x"},
            {"name":"Mal Nombre","url":"https://x"},
            {"name":"a__b","url":"https://x"},
            {"name":"linear","url":"https://mcp.linear.app/mcp"}]}"#,
        );
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].title, "linear");
        assert!(parse_store("no es json").is_empty());
    }
}
