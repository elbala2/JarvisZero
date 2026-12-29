# JarvisZero

Una capa común por debajo de **Claude Code**, **Codex**, **Antigravity** y **OpenCode**. Usa sus
aplicaciones de terminal, con la cuenta de cada una (no solo por API). Les aplica la **misma política
de permisos** y, cuando una llega a su límite o deja de funcionar, **pasa a la siguiente** de la lista.

Se usa de dos formas:

- **Como agente ACP** (`jarvis-zero acp`, [Agent Client Protocol](https://agentclientprotocol.com)
  por stdio). Lo usa Jarvis y lo puede usar cualquier cliente ACP, como Zed.
- **Desde la terminal** (`jarvis-zero run`).
- **Desde el móvil** (`jarvis-zero gateway`: WebSocket y API compatible con OpenAI para JarvisMobile).
- **Como librería** (`jarvis_zero`, `src/lib.rs`): la usa [JarvisAgents](../JarvisAgents), el servidor
  multiusuario y multiagente, que lanza un motor de JarvisZero por cada usuario y agente.

```
 Jarvis · Zed · terminal
          │  ACP (session/prompt, session/update, session/request_permission)
     jarvis-zero ── política de permisos ── modelos por prioridad y cambio al agotarse
   ┌──────┼───────────┬──────────────┐
 claude  codex     agy (Antigravity)  opencode
 (hook)  (app-server) (hook)          (ACP)
```

## Uso

```sh
cargo build --release
ln -s "$PWD/target/release/jarvis-zero" ~/.local/bin/jarvis-zero

jarvis-zero run "resume el README de esta carpeta"     # una orden en la carpeta actual
jarvis-zero run -m "codex, claude:haiku" -C ~/proyecto  # conversación (una orden por línea)
jarvis-zero run -s <sesión> "sigue"                     # retomar una sesión
jarvis-zero models                                      # la lista y cuáles están agotados
```

## Configuración

`~/.config/jarvis-zero/config.toml` (o la ruta de `JARVIS_ZERO_CONFIG`):

```toml
# Por prioridad, «programa:modelo». Programas: claude, codex, antigravity, opencode;
# con «-api» (claude-api, codex-api, antigravity-api) usan la clave de API en vez de la cuenta.
# «local» es el modelo pequeño de este ordenador (ver «Modelo local»).
models = ["claude:opus", "codex", "antigravity:gemini-4-hydrogen-medium", "opencode:opencode/deepseek-v4.1-flash-free"]
cooldown_minutes = 30   # cuánto se deja sin probar un modelo agotado
confirm_seconds = 180   # plazo para responder a una confirmación; después es «no»
system_prompt = ""      # instrucciones de sistema por defecto
permissions = "ask"     # ask: lo que toque preguntar se pregunta; deny: se deniega sin preguntar
```

Claves de API (solo con `-api`): las de `ANTHROPIC_API_KEY`, `CODEX_API_KEY` o `GEMINI_API_KEY`; si
no están, las del llavero (`secret-tool lookup service jarvis provider <programa>-api`, donde las
guarda la ventana de ajustes de Jarvis). Sin `-api` esas variables se quitan, para que se use la cuenta.

## Permisos

El **espacio de trabajo** es la carpeta de la sesión (`cwd` de ACP, o `-C` en la terminal). La
política es la de `jarvis-confirm` de Jarvis (`src/policy.rs`):

- **Se permite** leer y buscar, cualquier orden que no esté en la lista de arriesgadas, y escribir
  dentro del espacio de trabajo. Las rutas se comparan con los enlaces resueltos.
- **Se pregunta** si la orden es arriesgada (borrar, mover, `sudo`, instalar, `systemctl`, `git push`,
  redirecciones, código en línea de intérpretes…), si se escribe fuera del espacio de trabajo o si es
  una herramienta desconocida. Una aprobación vale 10 minutos para lo arriesgado pero no brusco;
  lo brusco (borrar, `sudo`, instalar…) se pregunta siempre.
- **Se deniega** lo catastrófico (`rm -rf /`, `mkfs`, `dd` a un disco…).
- **Siempre se pregunta** al tocar los controles: `.claude`, `.agents`, `.codex`, `.gemini`,
  `opencode.json` del espacio de trabajo, la configuración de cada programa y el propio JarvisZero.

Cuando toca preguntar, la pregunta va al cliente. En ACP es un `session/request_permission` con las
opciones «Permitir» y «Rechazar», y la pregunta en llano y el detalle en `_meta.jarvisZero`. En la
terminal se pregunta por `/dev/tty`. Sin respuesta en el plazo, o con cualquier fallo, es «no».

Cómo se engancha cada programa (comprobado con Claude Code 2.1.341, codex-cli 0.173, agy 1.5.24 y
opencode 2.4.3):

| Programa | Canal de permisos | Notas |
|---|---|---|
| Claude Code | Hook `PreToolUse` pasado con `--settings` solo para esa ejecución | No escribe nada en el espacio de trabajo. |
| Codex | `codex app-server` con `sandbox: workspace-write` y `approvalPolicy: on-request` | Dentro del espacio de trabajo no pregunta; fuera, sus peticiones pasan por la política. |
| Antigravity | Hook `PreToolUse` en `<espacio>/.agents/hooks.json` | Hace falta que la carpeta esté en `trustedWorkspaces` de `~/.gemini/antigravity-cli/settings.json`. **Sin el hook, agy ejecuta por su cuenta**: si no se puede dejar puesto, va en modo `plan`. agy solo frena con `deny`, así que el hook solo contesta `auto_approve` o `deny`. |
| OpenCode | ACP (`opencode acp`) con la configuración en `OPENCODE_CONFIG_CONTENT` | Leer pasa solo y todo lo demás es `ask`, que llega como `session/request_permission`. **Sin reglas `ask`, OpenCode lo permite todo.** Al rechazar, corta el turno sin decir nada; JarvisZero contesta entonces que no se ha hecho. |

Los hooks (`jarvis-zero hook`) preguntan al proceso que lleva el turno por un socket Unix
(`$XDG_RUNTIME_DIR/jarvis-zero-<pid>-<n>.sock`, modo 600) que solo existe durante ese turno.

## Cambio de modelo

- Se usa el primer modelo de la lista que no esté agotado.
- Un error de límite o cuota antes de que el modelo haga nada marca ese modelo como agotado durante
  `cooldown_minutes`. Se guarda en `~/.local/state/jarvis-zero/exhausted.json`, compartido entre
  procesos. Después se pasa al siguiente y se avisa con «Modelo cambiado a …».
- Si un programa falla de otra forma sin haber hecho nada (no está instalado, no hay sesión
  iniciada…), también se pasa al siguiente, pero sin marcarlo como agotado.
- Si la conversación la llevaba otro modelo, el nuevo primero la resume sin herramientas y empieza
  con ese resumen. Cada sesión guarda su transcripción en `~/.local/state/jarvis-zero/sessions/`.
- Si están agotados todos, se vuelven a probar todos.

## Conectores

Los conectores (servidores MCP remotos: Notion, Linear, GitHub, Figma…) son **comunes a todos los
modelos**. Los programas no ven cada conector: ven uno solo, el **puente** (`jarvis-zero mcp`, servidor
`conectores`), que se conecta a cada servicio y ofrece sus herramientas como `<conector>__<herramienta>`.
Se autoriza una vez y vale para Claude, Codex, Antigravity y OpenCode.

```sh
jarvis-zero connectors add linear https://mcp.linear.app/mcp --title Linear   # abre el navegador si pide permiso
jarvis-zero connectors list --check      # cada uno: conectado, autorizar o error
jarvis-zero connectors login linear      # volver a autorizar
jarvis-zero connectors remove linear
jarvis-zero connectors search trello     # registro oficial de MCP (solo los de un clic)
```

Con `--json` contestan un objeto con `ok` (lo usa la ventana de ajustes de Jarvis).

- **Lista:** `~/.config/jarvis-zero/connectors.json` (junto a `config.toml`).
- **Autorización:** OAuth 2.1 como pide MCP: se descubre el servidor de autorización (cabecera
  `WWW-Authenticate` y `.well-known`), JarvisZero se registra como cliente (registro dinámico), se abre el
  navegador con PKCE y un servidor local de un solo uso en `127.0.0.1` recoge el código. Los tokens van
  al **llavero** (`secret-tool`, servicio `jarvis-zero`, atributo `connector`) y se renuevan solos.
- **Sin llavero**: con `JARVIS_ZERO_SECRETS_DIR`, las autorizaciones van a archivos 0600 de esa carpeta
  (servidores sin sesión gráfica; JarvisAgents la pone por usuario).
- **Solo HTTP** («Streamable HTTP»): los conectores que piden una clave fija en una cabecera, o que solo
  tienen el transporte SSE antiguo, no se pueden añadir así.
- **Permisos:** lo que el servicio marca como de solo lectura (`readOnlyHint`) pasa solo; lo demás se
  pregunta por la puerta del turno (el puente la encuentra en `JARVIS_ZERO_GATE`). Si la herramienta no
  dice que es inofensiva (`destructiveHint: false`), se pregunta siempre, aunque haya una aprobación
  reciente. Sin puerta, o sin respuesta, es «no». Cada programa deja pasar las herramientas del puente
  sin preguntar otra vez.

Cómo le llega el puente a cada programa (solo si hay conectores, y nunca en los resúmenes):

| Programa | Cómo |
|---|---|
| Claude Code | `--mcp-config` solo para esa ejecución, con la puerta en `env`. |
| Codex | `-c mcp_servers.conectores.*` en el app-server, con `default_tools_approval_mode = "approve"` (ya pregunta el puente). |
| OpenCode | `mcpServers` de `session/new` (ACP), con la puerta en `env`. OpenCode 2 llama a las herramientas desde un programa corto (`execute`); como ese programa podría hacer más cosas, se pregunta siempre, diciendo qué conectores usa (y lo que cambia algo se vuelve a preguntar en el puente). |
| Antigravity | Solo lee conectores de su configuración global: se registra con `agy mcp add conectores` (y se quita si no hay conectores). La puerta le llega por herencia de `JARVIS_ZERO_GATE`; **sin comprobar** si agy se la pasa: si no, el puente deniega todo lo que no sea de solo lectura. |

Los conectores de claude.ai (Gmail, Calendar, Drive…) viven dentro de la cuenta de Claude y solo los
ve Claude: el puente no puede ofrecerlos a los demás.

## Gateway para el móvil

`jarvis-zero gateway` expone el cerebro (la misma lista de modelos y cambio al agotarse), los conectores
y la política de permisos a la app Android (JarvisMobile). Un solo puerto con:

| Ruta | Qué |
|---|---|
| `GET /ws` | WebSocket, protocolo v1 de `JarvisMobile/CONTRACT.md` §6 (más las extensiones de abajo). |
| `POST /v1/chat/completions` | API compatible con OpenAI, con `stream: true` (SSE) o sin él. |
| `GET /v1/models` | `jarvis-zero` (la lista que toque) y cada modelo de la lista. |
| `GET /health` | Sin token: `{"ok":true,"protocol":2,"protocols":[1,2]}`. |

```sh
jarvis-zero gateway token            # el token y las direcciones para ponerlas en la app
jarvis-zero gateway                  # arrancarlo (por defecto 0.0.0.0:8765)
jarvis-zero gateway --listen 127.0.0.1:8765
jarvis-zero gateway token --rotate   # otro token (el anterior deja de valer al reiniciar el gateway)
```

```toml
[gateway]
listen = "0.0.0.0:8765"   # dirección y puerto
allow_public = false      # solo red local: privadas, enlace local, la propia máquina y Tailscale (100.64/10)
workspace = ""            # carpeta de trabajo de las sesiones del móvil (vacío = la carpeta personal)
models = []               # lista propia para el móvil, p. ej. ["claude:sonnet", "local"] (vacía = `models`)
system_prompt = ""        # instrucciones añadidas para el móvil
device_tools = true       # ofrecer al modelo las herramientas del móvil
```

- **Token:** se genera la primera vez (32 bytes aleatorios) en `~/.config/jarvis-zero/gateway-token`
  con permisos 0600, junto a `config.toml` y fuera del repositorio. Por WebSocket va en `hello`; si no vale,
  el servidor cierra con **4401**. Por HTTP, `Authorization: Bearer <token>` (si no, 401).
- **Red:** las conexiones de fuera de la red local se rechazan (403) salvo con `allow_public = true`. No hay
  TLS: para salir de casa, mejor Tailscale/WireGuard que abrir el puerto.
- **Como servicio** (opcional): `~/.config/systemd/user/jarvis-zero-gateway.service` con
  `ExecStart=%h/.local/bin/jarvis-zero gateway` y `Restart=on-failure`; luego
  `systemctl --user enable --now jarvis-zero-gateway` (y abrir el puerto 8765/tcp en firewalld para la
  zona de casa si hace falta).

### Protocolo WebSocket (v1)

Mensajes JSON de una línea. Lo del contrato tal cual, y en **negrita** lo que añade JarvisZero:

Cliente → servidor:

```json
{"type":"hello","token":"…","device":"Pixel 9","protocol":1,"session":"jz-…","models":["claude:sonnet","local"],"tools":[…]}
{"type":"prompt","id":"p1","text":"¿qué tengo mañana?"}
{"type":"tool_result","id":"c1","result":{…}}
{"type":"permission_reply","id":"q1","allow":true}
{"type":"cancel","id":"p1"}
{"type":"ping"}
```

- `hello`: **`session`** (opcional) retoma una sesión anterior (la de `ready`); **`models`** (opcional)
  es la lista de modelos de esta conexión; **`tools`** (opcional) sustituye la lista de herramientas del
  móvil (forma MCP: `name`, `description`, `inputSchema`; o `parameters` como en OpenAI). Sin `tools`
  se usan las nueve del contrato (§7). Si `protocol` no es 1: `error` y cierre 4400.
- **`permission_reply`**: respuesta a un `permission_request`. Si no llega en `confirm_seconds`, es «no».
  Se pregunta en el dispositivo desde el que el usuario dio la última orden, aunque la tarea la encargara
  otro; si no puede enseñarla, en otro cliente conectado, y si una tarea del PC se queda sin nadie a quien
  preguntar, se espera a que alguno vuelva hasta agotar el plazo. Un cliente sin turno en marcha solo recibe
  preguntas si puso `"background_permissions": true` en su `hello`. `permission_expired` quita la pregunta
  (plazo agotado, cancelada o enviada a otro dispositivo).

Servidor → cliente:

```json
{"type":"ready","session":"jz-…","brain":"claude:opus","protocol":1,"models":[…],"tools":["calendar_list_events",…]}
{"type":"delta","id":"p1","text":"Mañana tienes…"}
{"type":"info","id":"p1","text":"Usando Bash: listar archivos","tool":"Bash"}
{"type":"tool_call","id":"c1","prompt":"p1","name":"calendar_create_event","args":{…}}
{"type":"permission_request","id":"q1","prompt":"p1","question":"Necesito permiso para …","detail":"…","tool":"Bash","timeout":180}
{"type":"permission_expired","id":"q1"}
{"type":"done","id":"p1","brain":"claude:opus"}
{"type":"error","id":"p1","message":"…","limit":false}
{"type":"pong"}
```

Si lo pide un conector, el `permission_request` trae además `connector`
(`{"name","title","tool","toolTitle","arguments","destructive"}`) para enseñarlo con sus datos. Y tras
cada herramienta de conector que no falla, si el turno viene del móvil, llega
`{"type":"connector_result","id":"p1","connector","title","tool","toolTitle","arguments","text","data"?}`
(texto recortado a 6000 caracteres; `data` es el contenido estructurado si cabe). Solo es para
mostrarlo: no hay que contestar.


- Cada orden termina con **un** `done` o **un** `error` (`limit: true` si es porque todos los modelos
  están agotados). Tras `cancel`, llega `done` con `"cancelled": true`. Una orden mientras otra sigue en
  marcha recibe `error` (van de una en una).
- `delta` lleva mensajes **completos** del modelo (los programas de debajo no dan trocitos); entre dos
  mensajes de la misma orden, el segundo empieza por una línea en blanco.
- `info`: avisos de JarvisZero (cambio de modelo, errores intermedios con `"error": true`) y cada
  herramienta del PC que se usa.
- **Herramientas del móvil:** el modelo las ve como herramientas MCP `movil__<nombre>` del puente de
  conectores (en Claude, `mcp__conectores__movil__…`), así que valen con los cuatro programas. Al usarlas,
  el gateway manda `tool_call` y espera el `tool_result` (hasta 100 s); el resultado vuelve al modelo tal
  cual. Si no llega, el error dice el destino y el motivo: `sin_conexion` (el móvil se ha ido),
  `sin_respuesta` (no ha contestado a tiempo) o `cancelado`. No pasan por la política: según el contrato, el móvil confirma en pantalla todo lo que tenga
  efecto fuera.
- **Permisos:** lo que el modelo haga en el PC pasa por la misma puerta y política que desde Jarvis o la
  terminal. Si toca preguntar, llega **`permission_request`** y el móvil contesta con
  `permission_reply`; sin respuesta a tiempo es «no» y llega **`permission_expired`** (para quitar la
  pregunta de la pantalla). Si el móvil se desconecta o cancela, todo lo pendiente es «no».
- Una conexión es una sesión de JarvisZero (guardada en `~/.local/state/jarvis-zero/sessions/`); el
  sistema incluye una nota para el móvil (respuestas breves, para voz, en español de España; usar
  `movil__current_time` para la hora local).

### Protocolo v2 (compatible con v1)

Con `"protocol": 2` en `hello` (con 1, o sin `protocol`, todo sigue igual que arriba y `ready` dice 1):

- **`hello.local_model`** `{"name": …}`: el cliente puede generar con un modelo propio. Si ningún modelo
  del servidor puede responder, llega un `info` y luego
  `{"type":"generate_request","id":"g1","prompt":"p1","messages":[…],"timeout":300}` (mensajes en forma
  OpenAI: sistema y lo último de la conversación, acabando en la orden). El cliente contesta
  `{"type":"generate_result","id":"g1","text":"…"}` (o `"error"`), y el turno sigue: `delta` con ese texto y
  `done` con `"fallback":"dispositivo"` y `brain` = `dispositivo:<nombre>`. La respuesta queda en la
  conversación. Si el cliente no declara modelo o falla, se prueba el de un **nodo** (`"fallback":"nodo"`);
  si tampoco, el `error` de siempre. Se eligió que el servidor pida la generación por el mismo socket (en vez
  de devolver el historial y que el cliente siga solo) porque así hay un único camino, el servidor conserva
  la conversación y el cliente no necesita lógica de turnos.
- **`ready`** añade `nodes` (nombres de los nodos conectados) y `features: ["nodes","generate"]`.
- **Nodos** (uso interno de JarvisAgents: un subagente se enlaza así con su orquestador): `hello` con `"role":"node"`, `"node":"pc"`, `tools` (forma MCP) y `local_model` opcional. El
  servidor contesta `ready` con `"role":"node"` y le manda `tool_call {id,name,args}`, `generate_request`,
  `cancel {id}` y `permission_reply {id,allow}`; el nodo contesta `tool_result {id,result}`,
  `generate_result`, y puede mandar `info {call,text}` y `permission_request {id,call,question,detail,tool}`
  (se le pregunta al cliente que pidió la herramienta). Sus herramientas le llegan al modelo como
  `<nodo>__<herramienta>` dentro del puente de conectores, **solo mientras el nodo está conectado**. El nombre
  del nodo: minúsculas, cifras y guiones; ni `movil` ni el de un conector.
- **Tareas del nodo (`<nodo>__ask`)**: el encargo se confirma al instante con un id (`tarea`) y la llamada
  espera como mucho 90 s (`espera`, 0–90). Si ha terminado devuelve `{"estado":"terminada","tarea","resultado"}`;
  si no, `{"estado":"en_curso","tarea","etapa","segundos"}` (no es un error) y la tarea **sigue en el PC**.
  `<nodo>__status {tarea, espera?}` (o `ask` con `tarea`) la consulta sin relanzarla:
  `en_curso`, `terminada`, `fallida` (`error: "tarea_fallida"`, con el motivo) o `sin_conexion` (el nodo no
  está conectado; la tarea no se da por perdida). Las tareas las guarda el gateway, no la conexión del nodo:
  sobreviven a una reconexión. El nodo tampoco las para al perder la conexión: guarda el resultado (6 h) y lo
  reenvía al reconectar (el gateway ignora los repetidos). Solo se paran si se cancela el turno o se revoca
  el dispositivo.
- **Señal de actividad**: el nodo manda cada 5 s `{"type":"ping"}` (para que túneles y proxies no corten un
  WebSocket callado) y, por cada tarea en marcha, `{"type":"progress","call":id,"stage":"Compilando…"}`
  (también en cuanto cambia). La etapa sale de lo que hace su asistente («Revisando archivos…»,
  «Editando archivos…», «Compilando…», «Ejecutando pruebas…», «Esperando tu confirmación…»…). El gateway
  se la pasa al cliente que hizo el encargo en el `heartbeat` del turno:
  `{"type":"heartbeat","id":"p1","stage":"Compilando…","tarea":"t…"}`; escritorio y móvil la muestran en
  lugar de «Pensando…».
- **Seguir una tarea desde el cliente** (sin pasar por el modelo):
  - cada vez que `<nodo>__ask`/`status` devuelve algo con id, el cliente del turno recibe
    `{"type":"task","id":"p1","tarea":"t…","estado":"en_curso","etapa":…,"entregada":true}` (sin el resultado);
    con `en_curso` o `sin_conexion` la guarda para recogerla, con `terminada`/`fallida` sabe que el modelo ya
    lo tiene;
  - si acaba y ninguna llamada del modelo esperaba el resultado, el gateway avisa a la conexión que la
    encargó (si sigue abierta): `{"type":"task_done","id":"p1","tarea":"t…","estado":"terminada","resultado":{…}}`;
  - el cliente pregunta cuando quiera `{"type":"task_status","id":"ts1","tarea":"t…"}` y recibe
    `{"type":"task","id":"ts1",…}` con el estado y, si ha terminado, el resultado y `entregada` (si ya lo
    tenía el modelo u otro aviso: entonces no hay que volver a contarlo). Un gateway sin esto contesta
    `error` con ese id.
  - y la para con `{"type":"task_cancel","id":"tc1","tarea":"t…"}`: se corta en su nodo, su final no se
    anuncia y contesta igual que `task_status`.

### Turnos del dispositivo, sesión caducada y herramientas del escritorio

- **`record`** `{"type":"record","id":"m1","user":"…","assistant":"…","model":"gemini-nano"}`: un turno que el
  dispositivo ha respondido entero con su propio modelo. Se apunta en la conversación sin ejecutar nada y se
  contesta `{"type":"recorded","id":"m1","session":"…","duplicate":false}`. Es idempotente por `id`: el cliente
  lo reenvía hasta recibir el acuse. El siguiente modelo del servidor lo ve en su resumen.
- **`auth_required`** `{"type":"auth_required","id":"p1","provider":"claude","name":"Claude opus","message":"…"}`:
  a un programa le falta la sesión o le ha caducado. Llega aunque después responda otro modelo. Si no
  responde ninguno, el `error` final lleva además `"auth":[{provider,name,message}]`.
- **Escritorio**: `hello.tools` de un cliente `desktop` se ofrecen como `pc__<herramienta>` y se piden por la
  misma conexión con `tool_call`, como las del móvil. Solo valen para su propia conversación.
- `ready.features` incluye `record` y `auth` si el gateway los tiene.

### API compatible con OpenAI

Para clientes que solo hablan OpenAI (el `OpenAiBrain` de la app con base URL `http://IP:8765/v1`):

- `model`: `jarvis-zero` (o vacío/`auto`) = la lista del gateway; también una entrada de la lista
  (`claude:sonnet`, `local`…). Otro nombre: 404.
- Sin estado, como OpenAI: cada petición es una conversación nueva; los mensajes anteriores van como
  contexto delante de la última orden de `user`, y los de `system` se suman a las instrucciones.
- **No hay forma de confirmar**: lo que necesite permiso se deniega (para eso está el WebSocket). Tampoco
  hay herramientas del móvil (se ignoran `tools` de la petición).
- Si todos los modelos fallan antes de responder: 429 (agotados) o 503, con el error en forma OpenAI.

## Modelo local

`local` (o `local:<modelo>`) es un modelo pequeño de este ordenador, para tareas simples y como respaldo:
con `[local] fallback = true` (por defecto) y un modelo configurado, se añade **solo al final de cualquier
lista**, así que contesta cuando los remotos fallan o están agotados. Para usarlo directamente:
`jarvis-zero run -m local "…"`, `models = ["local"]` en `[gateway]`, o `"model": "local"` por la API.

No tiene herramientas (contesta directamente y lo dice si le piden hacer algo) y JarvisZero guarda su
conversación para poder seguirla (`~/.local/state/jarvis-zero/local-sessions/`).

**Bajo demanda:** no está siempre cargado. La primera petición lo arranca (espera hasta
`start_seconds` a que cargue) y se descarga tras `idle_minutes` sin peticiones (por defecto 5), para no
ocupar la GPU:

- **llama-server** (llama.cpp): un vigilante aparte (`jarvis-zero local supervise`, en su propia sesión;
  sobrevive al proceso que lo lanzó) arranca `llama-server` solo en `127.0.0.1:<port>` y lo para tras ese
  tiempo. La última petición se apunta en `$XDG_RUNTIME_DIR/jarvis-zero-local.last` (también cada 30 s
  mientras genera); un cerrojo impide dos vigilantes. Registro en `~/.local/state/jarvis-zero/local.log`.
- **Ollama**: se pide con `keep_alive` = `idle_minutes`, así que Ollama descarga el modelo solo. Si el
  servicio no está en marcha y `ollama` está instalado, el vigilante arranca `ollama serve` y lo para igual.
- **openai**: cualquier servidor compatible ya en marcha (`url` con `/v1`); no se gestiona.

```toml
[local]
backend = "auto"     # auto: .gguf → llama-server; un nombre → Ollama
model = "~/.local/share/jarvis-zero/models/qwen2.5-3b-instruct-q4_k_m.gguf"
idle_minutes = 5
port = 8766          # llama-server
gpu_layers = 99      # -ngl (todo en la GPU)
context = 8192       # -c
command = ""         # ruta de llama-server u ollama si no están en el PATH
extra_args = []      # p. ej. ["--flash-attn", "on"]
url = ""             # «openai»: http://127.0.0.1:8080/v1 · «ollama»: otra que no sea la de siempre
fallback = true
start_seconds = 120
```

```sh
jarvis-zero local status        # qué hay configurado y si está cargado (--json)
jarvis-zero local ask "hola"    # probarlo (lo arranca si hace falta)
jarvis-zero local start | stop  # cargarlo ya / descargarlo ya
```

**Cómo poner uno** (en este equipo no hay llama.cpp, Ollama ni ningún .gguf todavía). Con la RTX 5070 Ti
(16 GB) va sobrado cualquier modelo de 3–8 B en Q4 (2–5 GB):

1. Instalar un servidor, uno de los dos:
   - llama.cpp: `sudo dnf install llama-cpp` (si el paquete de Fedora no trae CUDA, irá por CPU: mejor
     compilarlo con `cmake -B build -DGGML_CUDA=ON && cmake --build build -j` o usar la versión Vulkan
     de las releases de GitHub, y apuntar `command` a `llama-server`).
   - Ollama: `curl -fsSL https://ollama.com/install.sh | sh`.
2. Descargar un modelo pequeño:
   - llama.cpp: un GGUF Q4_K_M, p. ej. Qwen2.5-3B-Instruct (~2 GB) o Llama-3.2-3B-Instruct (~2 GB), en
     `~/.local/share/jarvis-zero/models/`, y su ruta en `model`.
   - Ollama: `ollama pull qwen2.5:3b` y `model = "qwen2.5:3b"`.
3. `jarvis-zero local ask "hola"` para comprobarlo.

## ACP: extensiones

- En `session/new` y `session/load`, `_meta.jarvisZero.models` es la lista de modelos de esa sesión,
  y `_meta.jarvisZero.systemPrompt` son sus instrucciones de sistema.
- Cada mensaje completo del modelo llega como un `agent_message_chunk` con
  `_meta.jarvisZero.message = true`. Los avisos llevan `notice` y los errores `error`. Entre mensajes
  va una línea en blanco, para los clientes que solo concatenan.
- Si ningún modelo puede responder, `session/prompt` devuelve un error con `data.limit` (`true` si
  era por límites).

## Con Jarvis

Jarvis lo usa si `[ia] jarvis_zero = true`: le manda su lista de modelos y sus instrucciones por
`_meta.jarvisZero`, y muestra las confirmaciones con su ventana. Busca `jarvis-zero` en el PATH o en
`~/.local/bin`. Con Claude, el `jarvis-confirm` de la carpeta de sesión deja decidir a JarvisZero
(variable `JARVIS_ZERO_GATE`) para no preguntar dos veces.

## Pendiente

- Comprobar Antigravity con agy 1.5.27: la cuota estaba agotada al escribir esto. Hasta entonces, el
  hook está probado con un agy falso y con agy 1.5.24 desde Jarvis.
- Si se confirma que va bien, quitar de Jarvis su propio código de proveedores (`ai/brain.rs`,
  `ai/providers.rs`, `ai/acp.rs`) y dejar solo el camino de JarvisZero.
- Conectores: probados de punta a punta con Claude Code (2.1.341) y OpenCode; sin probar con Codex
  (sin cuota) ni con Antigravity.
- Gateway: probado con pruebas de punta a punta (WebSocket y API OpenAI con un modelo local falso) y
  con curl; **sin probar con la app** (JarvisMobile aún no tiene `GatewayBrain`). Las extensiones del
  protocolo (`permission_request`/`permission_reply`/`permission_expired`, `hello.session/models/tools`)
  están documentadas aquí y faltan en `JarvisMobile/CONTRACT.md` §6.
- Modelo local: probado el arranque bajo demanda y la descarga con un `llama-server` falso; falta
  instalar llama.cpp u Ollama y un modelo de verdad.
- Antigravity con móvil: el puente se registra en su configuración global; si a la vez corre un turno sin
  móvil ni conectores, ese turno lo quita.
- Protocolo v2 y nodos: probados con pruebas de punta a punta (gateway real, nodo y móvil simulados por
  WebSocket) y desde JarvisAgents. El protocolo de nodos solo lo usa JarvisAgents por dentro, para enlazar
  a un orquestador con sus subagentes: ya no hay `jarvis-zero node` para conectar equipos.
