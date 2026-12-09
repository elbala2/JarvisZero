# JarvisZero

Una capa común por debajo de **Claude Code**, **Codex**, **Antigravity** y **OpenCode**. Usa sus
aplicaciones de terminal, con la cuenta de cada una (no solo por API). Les aplica la **misma política
de permisos** y, cuando una llega a su límite o deja de funcionar, **pasa a la siguiente** de la lista.

Se usa de dos formas:

- **Como agente ACP** (`jarvis-zero acp`, [Agent Client Protocol](https://agentclientprotocol.com)
  por stdio). Lo usa Jarvis y lo puede usar cualquier cliente ACP, como Zed.
- **Desde la terminal** (`jarvis-zero run`).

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
models = ["claude:opus", "codex", "antigravity:gemini-4-hydrogen-medium", "opencode:opencode/deepseek-v4.1-flash-free"]
cooldown_minutes = 30   # cuánto se deja sin probar un modelo agotado
confirm_seconds = 55    # plazo para responder a una confirmación; después es «no»
system_prompt = ""      # instrucciones de sistema por defecto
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
