//! Pruebas de punta a punta: el gateway de verdad, con el modelo «local» apuntando a un servidor
//! falso compatible con OpenAI (sin GPU ni modelos).

use super::*;
use std::io::Read;
use std::net::TcpStream;

/// Servidor falso: contesta «Eco: <última orden>» (y cuenta las peticiones).
fn fake_model() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for s in l.incoming().flatten() {
            let mut r = BufReader::new(s.try_clone().unwrap());
            let Ok(req) = read_request(&mut r) else {
                continue;
            };
            if req.method == "GET" {
                respond(&s, 200, &json!({"data": []}));
                continue;
            }
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            let last = body["messages"]
                .as_array()
                .and_then(|m| m.last())
                .map(|m| m["content"].as_str().unwrap_or("").to_string())
                .unwrap_or_default();
            let turns = body["messages"].as_array().map(|m| m.len()).unwrap_or(0);
            respond(
                &s,
                200,
                &json!({"choices": [{"message": {"role": "assistant", "content": format!("Eco: {last} ({turns})")}}]}),
            );
        }
    });
    port
}

const TOKEN: &str = "token-de-prueba-0123456789";

fn start_gateway() -> std::net::SocketAddr {
    crate::config::test_state_dir();
    let port = fake_model();
    let cfg = crate::config::parse(&format!(
        "models = ['local']\nconfirm_seconds = 5\n[gateway]\nworkspace = '/tmp'\n[local]\nbackend = 'openai'\nurl = 'http://127.0.0.1:{port}'\nmodel = 'falso'"
    ));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || accept_loop(listener, Arc::new(Server::new(cfg, TOKEN.into()))));
    addr
}

struct Phone {
    stream: TcpStream,
    reader: ws::Reader<BufReader<TcpStream>>,
}

impl Phone {
    fn connect(addr: std::net::SocketAddr) -> Phone {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        write!(stream, "GET /ws HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n").unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut head = String::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            head.push_str(&line);
            if line == "\r\n" {
                break;
            }
        }
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        assert!(head.contains("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));
        Phone {
            stream,
            reader: ws::Reader::new(reader, false),
        }
    }

    fn send(&mut self, v: Value) {
        ws::write_frame(
            &mut self.stream,
            ws::TEXT,
            v.to_string().as_bytes(),
            Some([7, 1, 9, 3]),
        )
        .unwrap();
    }

    fn recv(&mut self) -> ws::Message {
        self.reader.next().unwrap()
    }

    fn json(&mut self) -> Value {
        match self.recv() {
            ws::Message::Text(t) => serde_json::from_str(&t).unwrap(),
            other => panic!("se esperaba texto: {other:?}"),
        }
    }

    /// Los mensajes de una orden hasta `done` o `error`.
    fn until_end(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        loop {
            let m = self.json();
            let end = m["type"] == "done" || m["type"] == "error";
            out.push(m);
            if end {
                return out;
            }
        }
    }
}

#[test]
fn conversacion_por_websocket_con_el_modelo_local() {
    let addr = start_gateway();

    // Token malo: se cierra con 4401.
    let mut bad = Phone::connect(addr);
    bad.send(json!({"type": "hello", "token": "otro", "device": "Pixel", "protocol": 1}));
    assert_eq!(
        bad.recv(),
        ws::Message::Close(Some(session::CLOSE_UNAUTHORIZED))
    );

    let mut phone = Phone::connect(addr);
    phone.send(json!({"type": "hello", "token": TOKEN, "device": "Pixel 9", "protocol": 1}));
    let ready = phone.json();
    assert_eq!(ready["type"], "ready");
    assert_eq!(ready["brain"], "local");
    assert!(
        ready["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t == "calendar_create_event")
    );
    let sid = ready["session"].as_str().unwrap().to_string();

    phone.send(json!({"type": "ping"}));
    assert_eq!(phone.json()["type"], "pong");

    phone.send(json!({"type": "prompt", "id": "p1", "text": "hola"}));
    let msgs = phone.until_end();
    let delta = msgs.iter().find(|m| m["type"] == "delta").expect("delta");
    assert_eq!(delta["id"], "p1");
    // Sistema + orden = 2 mensajes.
    assert_eq!(delta["text"], "Eco: hola (2)");
    assert_eq!(msgs.last().unwrap()["type"], "done");
    assert_eq!(msgs.last().unwrap()["brain"], "local");

    // La conversación sigue (el modelo local recibe lo anterior).
    phone.send(json!({"type": "prompt", "id": "p2", "text": "¿y ahora?"}));
    let msgs = phone.until_end();
    assert_eq!(
        msgs.iter().find(|m| m["type"] == "delta").unwrap()["text"],
        "Eco: ¿y ahora? (4)"
    );
    drop(phone);

    // Retomar la sesión desde otra conexión.
    let mut again = Phone::connect(addr);
    again.send(json!({"type": "hello", "token": TOKEN, "device": "Pixel 9", "protocol": 1, "session": sid}));
    assert_eq!(again.json()["session"], sid);
    again.send(json!({"type": "nada"}));
    assert_eq!(again.json()["type"], "error");
}

fn http(addr: std::net::SocketAddr, method: &str, path: &str, token: &str, body: &Value) -> String {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let body = if body.is_null() {
        String::new()
    } else {
        body.to_string()
    };
    write!(s, "{method} {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    out
}

#[test]
fn api_compatible_con_openai() {
    let addr = start_gateway();
    assert!(http(addr, "GET", "/health", "", &Value::Null).contains("\"ok\":true"));
    assert!(http(addr, "GET", "/v1/models", "malo", &Value::Null).starts_with("HTTP/1.1 401"));
    let models = http(addr, "GET", "/v1/models", TOKEN, &Value::Null);
    assert!(
        models.contains("\"jarvis-zero\"") && models.contains("\"local\""),
        "{models}"
    );

    let req = json!({"model": "jarvis-zero", "messages": [{"role": "user", "content": "hola"}]});
    let plain = http(addr, "POST", "/v1/chat/completions", TOKEN, &req);
    assert!(plain.starts_with("HTTP/1.1 200"), "{plain}");
    assert!(
        plain.contains("\"object\":\"chat.completion\"") && plain.contains("Eco: hola"),
        "{plain}"
    );

    let mut req = req;
    req["stream"] = true.into();
    let sse = http(addr, "POST", "/v1/chat/completions", TOKEN, &req);
    assert!(sse.contains("Content-Type: text/event-stream"), "{sse}");
    assert!(
        sse.contains("chat.completion.chunk")
            && sse.contains("Eco: hola")
            && sse.trim_end().ends_with("data: [DONE]"),
        "{sse}"
    );

    let unknown = http(
        addr,
        "POST",
        "/v1/chat/completions",
        TOKEN,
        &json!({"model": "gpt-9", "messages": [{"role": "user", "content": "x"}]}),
    );
    assert!(unknown.starts_with("HTTP/1.1 404"), "{unknown}");
}

#[test]
fn la_puerta_ofrece_y_ejecuta_las_herramientas_del_movil() {
    use crate::gate::{Ask, Gate, HookServer};
    struct Phone;
    impl crate::engine::Sink for Phone {
        fn emit(&self, _: crate::engine::Out) {}
        fn ask(&self, _: &Ask) -> bool {
            false
        }
        fn device_tools(&self) -> Vec<Value> {
            device::default_tools()
        }
        fn device_call(&self, name: &str, args: &Value) -> Value {
            json!({"ok": true, "name": name, "args": args})
        }
    }
    let gate = Arc::new(Gate::new(
        std::path::Path::new("/tmp"),
        Arc::new(Phone),
        false,
    ));
    assert!(gate.has_device());
    let server = HookServer::start(gate).unwrap();
    let ask = |msg: Value| -> Value {
        let mut s = std::os::unix::net::UnixStream::connect(&server.path).unwrap();
        writeln!(s, "{msg}").unwrap();
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };
    assert_eq!(
        ask(json!({"format": "device_tools"}))["tools"]
            .as_array()
            .unwrap()
            .len(),
        device::default_tools().len()
    );
    let r = ask(
        json!({"format": "device", "hook": {"name": "web_open", "arguments": {"url": "https://a.es"}}}),
    );
    assert_eq!(r["result"]["args"]["url"], "https://a.es");
    // En los resúmenes (sin herramientas), nada.
    let summary = Gate::new(std::path::Path::new("/tmp"), Arc::new(Phone), true);
    assert!(!summary.has_device());
}

/// Un gateway cuyo único modelo falla siempre (el «local» apunta a un puerto cerrado).
fn start_broken_gateway() -> (std::net::SocketAddr, Arc<Server>) {
    crate::config::test_state_dir();
    let closed = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let cfg = crate::config::parse(&format!(
        "models = ['local']\nconfirm_seconds = 5\n[gateway]\nworkspace = '/tmp'\n[local]\nbackend = 'openai'\nurl = 'http://127.0.0.1:{closed}'\nmodel = 'roto'"
    ));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = Arc::new(Server::new(cfg, TOKEN.into()));
    let s = server.clone();
    std::thread::spawn(move || accept_loop(listener, s));
    (addr, server)
}

#[test]
fn protocolo_1_sigue_valiendo_y_el_2_anuncia_lo_nuevo() {
    let addr = start_gateway();
    let mut v1 = Phone::connect(addr);
    v1.send(json!({"type": "hello", "token": TOKEN, "device": "Viejo", "protocol": 1}));
    let ready = v1.json();
    assert_eq!(ready["protocol"], 1);
    assert!(ready.get("nodes").is_none());
    let mut v2 = Phone::connect(addr);
    v2.send(json!({"type": "hello", "token": TOKEN, "device": "Nuevo", "protocol": 2}));
    let ready = v2.json();
    assert_eq!(
        (
            ready["protocol"].as_u64(),
            ready["nodes"].as_array().map(Vec::len)
        ),
        (Some(2), Some(0))
    );
    let mut v9 = Phone::connect(addr);
    v9.send(json!({"type": "hello", "token": TOKEN, "protocol": 9}));
    assert_eq!(v9.json()["type"], "error");
    // Un nodo con protocolo 1: no.
    let mut old_node = Phone::connect(addr);
    old_node.send(json!({"type": "hello", "token": TOKEN, "protocol": 1, "role": "node"}));
    assert_eq!(old_node.json()["type"], "error");
}

#[test]
fn las_herramientas_del_nodo_se_enrutan_solo_si_esta_conectado() {
    use crate::engine::Sink;
    let (addr, server) = start_broken_gateway();
    assert!(server.nodes.get("pc").is_none());
    let mut node = Phone::connect(addr);
    node.send(json!({"type": "hello", "token": TOKEN, "protocol": 2, "role": "node", "node": "pc", "device": "Escritorio",
        "tools": super::nodes::tools("pc")}));
    let ready = node.json();
    assert_eq!(
        (ready["type"].as_str(), ready["role"].as_str()),
        (Some("ready"), Some("node"))
    );
    // El nodo aparece con sus herramientas (con su espacio de nombres).
    let tools = server.nodes.tools();
    assert!(
        tools.iter().any(|t| t["name"] == "ask" && t["_ns"] == "pc"),
        "{tools:?}"
    );

    // Quien pide: contesta «sí» a las preguntas y recoge los avisos.
    struct Asker(std::sync::Mutex<Vec<String>>);
    impl Sink for Asker {
        fn emit(&self, out: crate::engine::Out) {
            if let crate::engine::Out::Notice(t) = out {
                self.0.lock().unwrap().push(t);
            }
        }
        fn ask(&self, ask: &crate::gate::Ask) -> bool {
            self.0
                .lock()
                .unwrap()
                .push(format!("pregunta: {}", ask.question));
            true
        }
    }
    let asker = Arc::new(Asker(Default::default()));
    let pc = server.nodes.get("pc").unwrap();
    let a = asker.clone();
    let waiting = std::thread::spawn(move || {
        pc.call("ask", &json!({"prompt": "lista mis descargas"}), a, &|| {
            false
        })
    });
    let call = node.json();
    assert_eq!(
        (call["type"].as_str(), call["name"].as_str()),
        (Some("tool_call"), Some("ask"))
    );
    assert_eq!(call["args"]["prompt"], "lista mis descargas");
    // El nodo avisa, pregunta (llega a quien pidió) y contesta.
    node.send(json!({"type": "info", "call": call["id"], "text": "Usando Bash: listar"}));
    node.send(json!({"type": "permission_request", "id": "q1", "call": call["id"], "question": "Necesito permiso para borrar", "tool": "Bash"}));
    let reply = node.json();
    assert_eq!(
        (
            reply["type"].as_str(),
            reply["id"].as_str(),
            reply["allow"].as_bool()
        ),
        (Some("permission_reply"), Some("q1"), Some(true))
    );
    node.send(json!({"type": "tool_result", "id": call["id"], "result": {"text": "3 archivos"}}));
    assert_eq!(waiting.join().unwrap(), json!({"text": "3 archivos"}));
    let seen = asker.0.lock().unwrap().clone();
    assert!(
        seen.iter().any(|s| s.contains("Escritorio: Usando Bash")),
        "{seen:?}"
    );
    assert!(
        seen.iter()
            .any(|s| s.starts_with("pregunta: Necesito permiso para borrar")),
        "{seen:?}"
    );

    // Al desconectarse, desaparece.
    drop(node);
    let start = std::time::Instant::now();
    while server.nodes.get("pc").is_some() && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(server.nodes.get("pc").is_none() && server.nodes.tools().is_empty());
}

#[test]
fn una_tarea_larga_del_pc_vuelve_en_curso_y_se_recoge_tras_reconectar() {
    use crate::engine::Sink;
    let (addr, server) = start_broken_gateway();
    let hello = json!({"type": "hello", "token": TOKEN, "protocol": 2, "role": "node", "node": "pc", "device": "Escritorio",
        "tools": super::nodes::tools("pc")});
    let mut node = Phone::connect(addr);
    node.send(hello.clone());
    assert_eq!(node.json()["type"], "ready");
    let tools = server.nodes.tools();
    assert!(tools.iter().any(|t| t["name"] == "status" && t["_ns"] == "pc"), "{tools:?}");

    // Quien encarga: recoge las etapas que llegan con la señal de actividad.
    struct Asker(std::sync::Mutex<Vec<String>>);
    impl Sink for Asker {
        fn emit(&self, _: crate::engine::Out) {}
        fn ask(&self, _: &crate::gate::Ask) -> bool {
            false
        }
        fn stage(&self, task: &str, stage: &str) {
            self.0.lock().unwrap().push(format!("{task}: {stage}"));
        }
        fn task_done(&self, task: &str, status: &Value) -> bool {
            self.0.lock().unwrap().push(format!("fin {task}: {}", status["estado"].as_str().unwrap_or("?")));
            true
        }
    }
    let asker = Arc::new(Asker(Default::default()));
    let pc = server.nodes.get("pc").unwrap();

    // 1. El encargo vuelve con un id y «en_curso» al acabar la espera, no con un error.
    let a: Arc<dyn Sink> = asker.clone();
    let start = std::time::Instant::now();
    let waiting = std::thread::spawn(move || {
        pc.start_task(&json!({"prompt": "compila el proyecto", "espera": 2}), a, Duration::from_secs(2), &|| false, &|| false)
    });
    let call = node.json();
    assert_eq!((call["type"].as_str(), call["name"].as_str()), (Some("tool_call"), Some("ask")));
    assert_eq!(call["args"], json!({"prompt": "compila el proyecto"}), "sin «espera» ni «tarea» para el PC");
    let id = call["id"].as_str().unwrap().to_string();
    node.send(json!({"type": "progress", "call": id, "stage": "Compilando…"}));
    let r = waiting.join().unwrap();
    assert!(start.elapsed() >= Duration::from_secs(2) && start.elapsed() < Duration::from_secs(6));
    assert_eq!((r["estado"].as_str(), r["tarea"].as_str()), (Some("en_curso"), Some(id.as_str())), "{r}");
    assert!(r.get("error").is_none(), "en curso no es un error: {r}");
    assert_eq!(r["etapa"], "Compilando…");
    assert!(r["detail"].as_str().unwrap().contains("el PC «pc»"), "{r}");
    assert_eq!(asker.0.lock().unwrap().clone(), [format!("{id}: Compilando…")]);

    // 2. La consulta no vuelve a encargar nada.
    let r = server.nodes.task("pc", &id, Duration::ZERO, &|| false);
    assert_eq!(r["estado"], "en_curso", "{r}");
    let r = server.nodes.task("portatil", &id, Duration::ZERO, &|| false);
    assert_eq!(r["error"], "tarea_desconocida", "la tarea es de otro equipo: {r}");
    assert_eq!(server.nodes.task("pc", "t-no", Duration::ZERO, &|| false)["error"], "tarea_desconocida");

    // 3. Se corta el nodo: «sin_conexion», que nombra al PC y no da la tarea por perdida.
    drop(node);
    let start = std::time::Instant::now();
    while server.nodes.get("pc").is_some() && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let r = server.nodes.task("pc", &id, Duration::ZERO, &|| false);
    assert_eq!((r["estado"].as_str(), r["error"].as_str()), (Some("sin_conexion"), Some("sin_conexion")), "{r}");
    assert!(r["detail"].as_str().unwrap().contains("el PC «pc» no está conectado"), "{r}");
    // Sigue pudiendo consultarla: `pc__status` se ofrece aunque el PC no esté (y solo eso).
    let offline = server.nodes.tools();
    assert_eq!(offline.len(), 1, "{offline:?}");
    assert_eq!((offline[0]["name"].as_str(), offline[0]["_ns"].as_str()), (Some("status"), Some("pc")));

    // 4. Se reconecta y entrega el resultado que tenía guardado: se recoge por el id (esperando).
    let mut node = Phone::connect(addr);
    node.send(hello.clone());
    assert_eq!(node.json()["type"], "ready");
    let nodes = server.clone();
    let id2 = id.clone();
    let collecting = std::thread::spawn(move || nodes.nodes.task("pc", &id2, Duration::from_secs(10), &|| false));
    std::thread::sleep(Duration::from_millis(300));
    node.send(json!({"type": "tool_result", "id": id, "result": {"text": "compilado sin errores", "session": "s1"}}));
    let r = collecting.join().unwrap();
    assert_eq!(r["estado"], "terminada", "{r}");
    assert_eq!(r["resultado"]["text"], "compilado sin errores");
    // Lo recogió una llamada del modelo que esperaba: no se avisa aparte al cliente.
    assert!(!asker.0.lock().unwrap().iter().any(|s| s.starts_with("fin ")), "{:?}", asker.0.lock().unwrap());
    // Un reenvío repetido no cambia nada.
    node.send(json!({"type": "tool_result", "id": id, "result": {"error": "fallo", "detail": "otro"}}));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(server.nodes.task("pc", &id, Duration::ZERO, &|| false)["estado"], "terminada");

    // 5. Una tarea que falla en el PC: «fallida», distinta de «sin_conexion» y de «en_curso».
    let pc = server.nodes.get("pc").unwrap();
    let a: Arc<dyn Sink> = asker.clone();
    let waiting = std::thread::spawn(move || {
        pc.start_task(&json!({"prompt": "borra"}), a, Duration::from_secs(10), &|| false, &|| false)
    });
    let call = node.json();
    node.send(json!({"type": "tool_result", "id": call["id"], "result": {"error": "fallo", "detail": "no hay modelos"}}));
    let r = waiting.join().unwrap();
    assert_eq!((r["estado"].as_str(), r["error"].as_str()), (Some("fallida"), Some("tarea_fallida")), "{r}");
    assert!(r["detail"].as_str().unwrap().contains("no hay modelos") && r["detail"].as_str().unwrap().contains("el PC «pc»"));

    // 6. Termina cuando nadie la espera: se avisa a quien la encargó (`task_done`) y el cliente, al
    // preguntar, sabe que ya le había llegado.
    let pc = server.nodes.get("pc").unwrap();
    let a: Arc<dyn Sink> = asker.clone();
    let r = pc.start_task(&json!({"prompt": "larga"}), a, Duration::ZERO, &|| false, &|| false);
    assert_eq!(r["estado"], "en_curso", "{r}");
    let call = node.json();
    let late = call["id"].as_str().unwrap().to_string();
    assert_eq!(server.nodes.task_for_client(&late)["estado"], "en_curso");
    node.send(json!({"type": "tool_result", "id": late, "result": {"text": "hecho tarde"}}));
    let start = std::time::Instant::now();
    while !asker.0.lock().unwrap().contains(&format!("fin {late}: terminada")) && start.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(asker.0.lock().unwrap().contains(&format!("fin {late}: terminada")), "{:?}", asker.0.lock().unwrap());
    let c = server.nodes.task_for_client(&late);
    assert_eq!((c["estado"].as_str(), c["entregada"].as_bool()), (Some("terminada"), Some(true)), "{c}");
    assert_eq!(c["resultado"]["text"], "hecho tarde");
    assert_eq!(server.nodes.task_for_client("t-no")["error"], "tarea_desconocida");

    // El cliente para una que sigue: se le dice al nodo y su final no se anuncia.
    let pc = server.nodes.get("pc").unwrap();
    let a: Arc<dyn Sink> = asker.clone();
    pc.start_task(&json!({"prompt": "otra larga"}), a, Duration::ZERO, &|| false, &|| false);
    let stopped = node.json()["id"].as_str().unwrap().to_string();
    assert_eq!(server.nodes.cancel_for_client(&stopped)["estado"], "en_curso");
    let m = node.json();
    assert_eq!((m["type"].as_str(), m["id"].as_str()), (Some("cancel"), Some(stopped.as_str())), "{m}");
    node.send(json!({"type": "tool_result", "id": stopped, "result": {"error": "cancelado", "detail": "se ha cancelado"}}));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(server.nodes.task_for_client(&stopped)["estado"], "fallida");
    assert!(!asker.0.lock().unwrap().iter().any(|s| s.starts_with(&format!("fin {stopped}"))));
    assert_eq!(server.nodes.cancel_for_client("t-no")["error"], "tarea_desconocida");

    // 7. Sin «prompt» no se encarga nada.
    let pc = server.nodes.get("pc").unwrap();
    let a: Arc<dyn Sink> = asker.clone();
    assert_eq!(pc.start_task(&json!({}), a, Duration::ZERO, &|| false, &|| false)["error"], "falta_prompt");
}

#[test]
fn el_cliente_consulta_una_tarea_por_su_id() {
    let (addr, _) = start_broken_gateway();
    let mut phone = Phone::connect(addr);
    phone.send(json!({"type": "hello", "token": TOKEN, "device": "Pixel", "protocol": 2}));
    assert_eq!(phone.json()["type"], "ready");
    phone.send(json!({"type": "task_status", "id": "r1", "tarea": "t-no-existe"}));
    let r = phone.json();
    assert_eq!(
        (r["type"].as_str(), r["id"].as_str(), r["error"].as_str()),
        (Some("task"), Some("r1"), Some("tarea_desconocida")),
        "{r}"
    );
}

#[test]
fn respaldo_con_el_modelo_local_del_que_pide() {
    let (addr, _) = start_broken_gateway();
    let mut phone = Phone::connect(addr);
    phone.send(json!({"type": "hello", "token": TOKEN, "device": "Pixel", "protocol": 2, "local_model": {"name": "gemma-3n"}}));
    assert_eq!(phone.json()["type"], "ready");
    phone.send(json!({"type": "prompt", "id": "p1", "text": "hola"}));
    let generate = loop {
        let m = phone.json();
        assert_ne!(m["type"], "done", "{m}");
        assert_ne!(m["type"], "error", "{m}");
        if m["type"] == "generate_request" {
            break m;
        }
    };
    let messages = generate["messages"].as_array().unwrap();
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(
        (
            messages.last().unwrap()["role"].as_str(),
            messages.last().unwrap()["content"].as_str()
        ),
        (Some("user"), Some("hola"))
    );
    phone.send(json!({"type": "generate_result", "id": generate["id"], "text": "Hola, soy el modelo del móvil."}));
    let rest = phone.until_end();
    assert!(
        rest.iter()
            .any(|m| m["type"] == "delta" && m["text"] == "Hola, soy el modelo del móvil."),
        "{rest:?}"
    );
    let done = rest.last().unwrap();
    assert_eq!(
        (
            done["type"].as_str(),
            done["fallback"].as_str(),
            done["brain"].as_str()
        ),
        (
            Some("done"),
            Some("dispositivo"),
            Some("dispositivo:gemma-3n")
        )
    );

    // Si el dispositivo tampoco puede: error, como siempre.
    phone.send(json!({"type": "prompt", "id": "p2", "text": "otra"}));
    let generate = loop {
        let m = phone.json();
        if m["type"] == "generate_request" {
            break m;
        }
    };
    // La conversación sigue: lo anterior va también.
    assert!(
        generate["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["content"] == "Hola, soy el modelo del móvil.")
    );
    phone.send(json!({"type": "generate_result", "id": generate["id"], "error": "sin memoria"}));
    assert_eq!(phone.until_end().last().unwrap()["type"], "error");

    // Un cliente v1 no recibe nunca `generate_request`.
    let mut v1 = Phone::connect(addr);
    v1.send(json!({"type": "hello", "token": TOKEN, "protocol": 1, "local_model": {"name": "x"}}));
    v1.json();
    v1.send(json!({"type": "prompt", "id": "p1", "text": "hola"}));
    assert!(
        v1.until_end()
            .iter()
            .all(|m| m["type"] != "generate_request")
    );
}

#[test]
fn no_hay_fallback_implicitamente_al_modelo_local_de_un_nodo() {
    let (addr, _) = start_broken_gateway();
    let mut node = Phone::connect(addr);
    node.send(json!({"type": "hello", "token": TOKEN, "protocol": 2, "role": "node", "node": "pc", "device": "Escritorio",
        "tools": super::nodes::tools("pc"), "local_model": {"name": "qwen2.5-3b"}}));
    assert_eq!(node.json()["type"], "ready");
    let mut phone = Phone::connect(addr);
    phone.send(json!({"type": "hello", "token": TOKEN, "device": "Pixel", "protocol": 2}));
    assert_eq!(phone.json()["nodes"], json!(["pc"]));
    phone.send(json!({"type": "prompt", "id": "p1", "text": "hola"}));
    let rest = phone.until_end();
    assert_eq!(rest.last().unwrap()["type"], "error");
    assert!(!rest.iter().any(|m| m["type"] == "generate_request"));
}

#[test]
fn lo_que_responde_un_dispositivo_solo_queda_en_la_conversacion() {
    let addr = start_gateway();
    let mut phone = Phone::connect(addr);
    phone.send(json!({"type": "hello", "token": TOKEN, "device": "Pixel", "protocol": 2}));
    let ready = phone.json();
    assert!(ready["features"].as_array().unwrap().iter().any(|f| f == "record"));
    let turn = json!({"type": "record", "id": "m1", "user": "¿capital de Francia?", "assistant": "París.", "model": "gemini-nano"});
    phone.send(turn.clone());
    let ack = phone.json();
    assert_eq!((ack["type"].as_str(), ack["id"].as_str(), ack["duplicate"].as_bool()), (Some("recorded"), Some("m1"), Some(false)));
    assert_eq!(ack["session"], ready["session"]);
    // Un reenvío (el acuse se perdió) no lo apunta dos veces.
    phone.send(turn);
    assert_eq!(phone.json()["duplicate"], true);
    phone.send(json!({"type": "record", "id": "m2", "user": "x"}));
    assert_eq!(phone.json()["type"], "error");
    let s = crate::agent::Session::load(ready["session"].as_str().unwrap()).unwrap();
    assert_eq!(s.transcript, [("usuario".into(), "¿capital de Francia?".into()), ("asistente".to_string(), "París.".to_string())]);
    assert_eq!(s.current.as_deref(), Some("dispositivo:gemini-nano"));
}

#[test]
fn el_escritorio_hace_lo_suyo_por_su_propia_conexion() {
    let (addr, server) = start_broken_gateway();
    let mut pc = Phone::connect(addr);
    pc.send(json!({"type": "hello", "token": TOKEN, "protocol": 2, "client": "desktop", "device": "Escritorio",
        "tools": [{"name": "ask", "description": "Hace algo en este ordenador", "inputSchema": {"type": "object"}}]}));
    assert_eq!(pc.json()["tools"], json!(["ask"]));
    assert!(server.nodes.names().is_empty(), "no es un nodo: solo sirve a su conversación");
    // Un escritorio que no ofrece nada (o un orquestador) no tiene herramientas.
    let mut other = Phone::connect(addr);
    other.send(json!({"type": "hello", "token": TOKEN, "protocol": 2, "client": "desktop"}));
    assert_eq!(other.json()["tools"], json!([]));
}
