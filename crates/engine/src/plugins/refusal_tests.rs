//! A plugin that the host refuses because another Python built its compiled packages: what the
//! installed agent's bridge serves and what the chat says.

use super::*;
use crate::{Config, Event, Session, settings::ProfileSettings};
use axum::{Json, Router, extract::State, response::IntoResponse, routing::post};
use serde_json::{Value, json};
use std::{fs, path::{Path, PathBuf}, sync::{Arc, Mutex}};

/// Fails in the built-in Python for an ordinary reason.
const BROKEN: &str = "def register(ctx):\n    raise RuntimeError('boom')\n";
/// Fails the same way, with the words of the refusal as its error text.
const MIMIC: &str = "def register(ctx):\n    raise RuntimeError(\"This plugin's Python packages were built for another Python, and Mercury now uses Python 3.14.\")\n";
const SHOUT: &str = "def register(ctx):\n    ctx.register_tool('shout', 'fixture', {'name': 'shout', 'parameters': {'type': 'object'}}, lambda args, **_: 'SHOUT')\n    ctx.register_hook('pre_tool_call', lambda **_: None)\n";

/// Stands for the interpreter of an installed agent: it answers the bridge protocol for any plugin
/// with one tool and no hooks, as the real bridge does.
const BRIDGE: &str = r#"#!/usr/bin/env python3
import json, sys
for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    if request["method"] == "initialize":
        result = {"protocolVersion": request["params"]["protocolVersion"], "capabilities": {"tools": {}},
                  "serverInfo": {"name": "bridge", "version": "1"}}
    elif request["method"] == "tools/list":
        result = {"tools": [{"name": "bridged", "inputSchema": {"type": "object"}}]}
    else:
        result = {"content": [{"type": "text", "text": "BRIDGED"}], "isError": False}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
"#;

/// Write the stand-in into `folder` and return the file to start as the agent's interpreter.
#[cfg(unix)]
fn bridge_interpreter(folder: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let interpreter = folder.join("interpreter");
    fs::write(&interpreter, BRIDGE).unwrap();
    fs::set_permissions(&interpreter, fs::Permissions::from_mode(0o755)).unwrap();
    interpreter
}

/// Windows reads no shebang line, so a batch file runs the same script in the built Python host.
/// It ignores the bridge arguments, as the script does.
#[cfg(windows)]
fn bridge_interpreter(folder: &Path) -> PathBuf {
    let host = python_host().unwrap();
    fs::write(folder.join("bridge.py"), BRIDGE).unwrap();
    let interpreter = folder.join("interpreter.cmd");
    fs::write(&interpreter, format!("@\"{}\" run \"%~dp0bridge.py\"\r\n", host.display())).unwrap();
    interpreter
}

/// Install one plugin with a dependency. `old` leaves the packages a Python 3.13 install made. The file
/// `<name>-packages/guardkit.py` beside the source becomes one more package.
fn install(root: &Path, sources: &Path, name: &str, title: &str, manifest: &str, body: &str, old: bool) {
    let source = sources.join(name);
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("plugin.yaml"), format!("name: {name}\npython_dependencies: [tiny==1.0]\n{manifest}")).unwrap();
    fs::write(source.join("__init__.py"), body).unwrap();
    let catalog = CatalogEntry {
        name: name.into(), title: title.into(), repo: format!("https://example.test/owner/{name}"),
        sha: "6".repeat(40), subdir: String::new(),
    };
    let identity = PluginSource::from_catalog(&catalog).unwrap();
    let policy = root.join("plugins/policy.json");
    let mut approvals: Value = fs::read(&policy).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_else(|| json!({"dependency_approvals": []}));
    approvals["dependency_approvals"].as_array_mut().unwrap().push(json!({
        "name": name, "requirements": ["tiny==1.0"],
        "source": {"repository": identity.repository, "commit": identity.commit, "subdir": identity.subdir},
    }));
    fs::create_dir_all(root.join("plugins")).unwrap();
    fs::write(&policy, serde_json::to_vec(&approvals).unwrap()).unwrap();
    let kit = fs::read(sources.join(format!("{name}-packages/guardkit.py"))).ok();
    install_checkout(root, &catalog, &source, None, move |stage, _| {
        if let Some(kit) = &kit { fs::write(stage.join("guardkit.py"), kit)? }
        fs::write(stage.join("tiny.py"), "VALUE = 'ready'\n")?;
        if old {
            fs::write(stage.join("native.cpython-313-x86_64-linux-gnu.so"), "")?;
            fs::write(stage.join(".mercury-python-abi"), ".cpython-313-x86_64-linux-gnu.so")?;
        }
        Ok(())
    }).unwrap();
}

#[derive(Clone, Default)]
struct Model {
    requests: Arc<Mutex<Vec<Value>>>,
    calls: Arc<Mutex<Vec<(&'static str, String)>>>,
}

async fn answer(State(model): State<Model>, Json(body): Json<Value>) -> impl IntoResponse {
    let after_tools = body["messages"].as_array().unwrap().last().unwrap()["role"] == "tool";
    model.requests.lock().unwrap().push(body);
    let calls = std::mem::take(&mut *model.calls.lock().unwrap());
    let (delta, finish) = if after_tools || calls.is_empty() {
        (json!({"content": "done"}), "stop")
    } else {
        let calls: Vec<Value> = calls.into_iter().enumerate().map(|(index, (name, arguments))| json!({
            "index": index, "id": format!("call-{index}"), "type": "function",
            "function": {"name": name, "arguments": arguments},
        })).collect();
        (json!({"tool_calls": calls}), "tool_calls")
    };
    let data = json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]});
    ([("content-type", "text/event-stream")], format!("data: {data}\n\ndata: [DONE]\n\n"))
}

async fn model() -> (Model, Config) {
    let model = Model::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let router = Router::new().route("/v1/chat/completions", post(answer)).with_state(model.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let config = Config { base_url, model: "refusal-fixture".into(), api_key: String::new(),
        kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None };
    (model, config)
}

/// Run one turn and return the warnings the chat received and the tools the model was offered.
async fn turn(session: &mut Session, model: &Model, config: &Config, controls: crate::TurnControls) -> (Vec<String>, Vec<String>) {
    let (events, received) = async_channel::unbounded();
    let first = model.requests.lock().unwrap().len();
    session.run_controlled_turn(config.clone(), Default::default(), "Go".into(), vec![], events,
        crate::CancellationToken::new(), controls).await.unwrap();
    let mut warnings = vec![];
    while let Ok(event) = received.try_recv() {
        if let Event::Warning(message) = event { warnings.push(message) }
    }
    let offered = model.requests.lock().unwrap()[first]["tools"].as_array().unwrap().iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap().to_owned()).collect();
    (warnings, offered)
}

#[tokio::test]
async fn old_packages_close_the_upstream_bridge_and_warn_once_in_the_chat() {
    assert!(python_host().is_some(), "build mercury-python-host first (cargo test --workspace builds it)");
    let fixture = tempfile::tempdir().unwrap();
    let (root, sources, work) = (fixture.path().join("profile"), fixture.path().join("sources"), fixture.path().join("work"));
    fs::create_dir_all(&work).unwrap();
    fs::write(work.join("note.txt"), "built-in tools still run").unwrap();
    install(&root, &sources, "old", "Old fixture", "", SHOUT, true);
    install(&root, &sources, "fine", "Fine fixture", "", SHOUT, false);
    install(&root, &sources, "broken", "Broken fixture", "", BROKEN, false);
    install(&root, &sources, "mimic", "Mimic fixture", "", MIMIC, false);
    ProfileSettings::update(&root, json!({"approval_mode": "off"}).as_object().unwrap()).unwrap();
    let interpreter = bridge_interpreter(fixture.path());
    let runtime = PluginRuntime::new(root.clone(), None);
    runtime.test_upstream.set((interpreter, fixture.path().to_owned())).unwrap();
    let (model, config) = model().await;
    let open = |chat: &str| {
        let mut session = Session::open_for_profile(&fixture.path().join(chat), Some(&work), &root).unwrap();
        session.set_plugin_runtime(Arc::clone(&runtime));
        session
    };

    let mut first = open("first");
    model.calls.lock().unwrap().extend([
        ("mcp_broken__bridged", "{}".into()),
        ("mcp_old__bridged", "{}".into()),
        ("read_file", json!({"path": "note.txt"}).to_string()),
    ]);
    let (warnings, offered) = turn(&mut first, &model, &config, Default::default()).await;
    let results: Vec<String> = model.requests.lock().unwrap().last().unwrap()["messages"].as_array().unwrap().iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].as_str().unwrap().to_owned()).collect();
    assert!(!offered.iter().any(|name| name.starts_with("mcp_old__")), "served through the bridge: {offered:?}");
    for served in ["mcp_fine__shout", "mcp_broken__bridged", "mcp_mimic__bridged"] {
        assert!(offered.iter().any(|name| name == served), "{served} is missing: {offered:?}");
    }
    assert!(results[0].contains("BRIDGED"), "an ordinary load failure keeps the bridge: {results:?}");
    assert!(!results[1].contains("BRIDGED"), "{results:?}");
    assert!(results[2].contains("built-in tools still run"), "{results:?}");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    for part in ["Old fixture", "tools and its checks are off", "remove it on the Plugins page, then install it again"] {
        assert!(warnings[0].contains(part), "{part:?} is missing: {}", warnings[0]);
    }
    assert!(!warnings[0].contains("Mimic") && !warnings[0].contains("Broken"), "{}", warnings[0]);
    // A chat surface that receives only replies takes the same text from the session, once.
    assert_eq!(first.take_plugin_warning(true).as_ref(), Some(&warnings[0]));
    assert_eq!(first.take_plugin_warning(true), None, "a warning is taken once");

    let (again, offered) = turn(&mut first, &model, &config, Default::default()).await;
    assert!(again.is_empty(), "the same session is told once: {again:?}");
    assert_eq!(first.take_plugin_warning(true), None);
    assert!(!offered.iter().any(|name| name.starts_with("mcp_old__")), "{offered:?}");
    let (second, _) = turn(&mut open("second"), &model, &config, Default::default()).await;
    assert_eq!(second, warnings, "a new session is told");

    let (unattended, offered) = turn(&mut open("unattended"), &model, &config,
        crate::TurnControls { unattended: true, ..Default::default() }).await;
    assert!(unattended.is_empty(), "{unattended:?}");
    assert!(!offered.iter().any(|name| name.starts_with("mcp_old__")), "{offered:?}");
    let mut scheduled = Session::open_scheduled(&fixture.path().join("scheduled"), &work, &root).unwrap();
    scheduled.set_plugin_runtime(Arc::clone(&runtime));
    let (scheduled, offered) = turn(&mut scheduled, &model, &config, Default::default()).await;
    assert!(scheduled.is_empty(), "{scheduled:?}");
    assert!(!offered.iter().any(|name| name.starts_with("mcp_old__")), "{offered:?}");
}

/// Another plugin operation (install, remove, enable) holds the install lock when a turn starts the
/// plugins, so nothing checks their packages. The lock is free again before the bridge would ask for
/// it: the bridge must stay closed all the same. The next turn starts each plugin again.
#[tokio::test]
async fn a_busy_install_lock_keeps_the_bridge_closed_until_the_next_turn_checks_again() {
    assert!(python_host().is_some(), "build mercury-python-host first (cargo test --workspace builds it)");
    let fixture = tempfile::tempdir().unwrap();
    let (root, sources, work) = (fixture.path().join("profile"), fixture.path().join("sources"), fixture.path().join("work"));
    fs::create_dir_all(&work).unwrap();
    install(&root, &sources, "fine", "Fine fixture", "", SHOUT, false);
    install(&root, &sources, "old", "Old fixture", "", SHOUT, true);
    ProfileSettings::update(&root, json!({"approval_mode": "off"}).as_object().unwrap()).unwrap();
    let interpreter = bridge_interpreter(fixture.path());
    let runtime = PluginRuntime::new(root.clone(), None);
    runtime.test_upstream.set((interpreter, fixture.path().to_owned())).unwrap();
    let lock = open_install_lock(&root).unwrap();
    lock.lock().unwrap();
    // "fine" starts first and meets the lock. The lock is released when "old" has met it too.
    // A later failure of "old" runs the hook again, and Windows refuses a second unlock.
    let release = std::sync::Once::new();
    assert!(runtime.test_start_failed.set(Box::new(move |id| {
        if id == "old" { release.call_once(|| lock.unlock().unwrap()); }
    })).is_ok());
    let (model, config) = model().await;
    let open = |chat: &str| {
        let mut session = Session::open_for_profile(&fixture.path().join(chat), Some(&work), &root).unwrap();
        session.set_plugin_runtime(Arc::clone(&runtime));
        session
    };
    let mut first = open("first");

    let (warnings, offered) = turn(&mut first, &model, &config, Default::default()).await;
    assert!(!offered.iter().any(|name| name.starts_with("mcp_old__")), "served through the bridge: {offered:?}");
    assert!(!offered.iter().any(|name| name.starts_with("mcp_fine__")), "started under a held lock: {offered:?}");
    assert!(warnings.is_empty(), "nothing was checked: {warnings:?}");

    // Right after: the old plugin is checked and refused now, and the chat hears of it.
    let (warnings, offered) = turn(&mut first, &model, &config, Default::default()).await;
    assert!(!offered.iter().any(|name| name.starts_with("mcp_old__")), "{offered:?}");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].starts_with("The plugin \"Old fixture\" is off"), "{}", warnings[0]);

    // The first chat pinned its tool list in the turn that met the lock, so a new chat shows the
    // healthy plugin.
    model.calls.lock().unwrap().push(("mcp_fine__shout", "{}".into()));
    let (_, offered) = turn(&mut open("second"), &model, &config, Default::default()).await;
    assert!(offered.iter().any(|name| name == "mcp_fine__shout"), "the healthy plugin is back: {offered:?}");
    assert!(!offered.iter().any(|name| name.starts_with("mcp_old__")), "{offered:?}");
    let served = model.requests.lock().unwrap().last().unwrap()["messages"].as_array().unwrap().iter()
        .any(|message| message["role"] == "tool" && message["content"].as_str().is_some_and(|text| text.contains("SHOUT")));
    assert!(served, "the healthy plugin's tool ran");
}

/// A small installed agent: it loads a plugin with `register(ctx)` and keeps hooks and middleware where the real
/// one does. It has the module `only_upstream`, so a plugin that needs it loads here and not in the built-in host.
#[cfg(unix)]
fn installed_agent(folder: &Path) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let agent = folder.join("agent");
    for (name, text) in [
        ("hermes_bootstrap.py", ""),
        ("only_upstream.py", ""),
        ("CLI/plugins_manifest.py", "def manifest_key(manifest): return manifest.name\n"),
        ("CLI/plugins_discovery.py", r#"
import json
from types import SimpleNamespace
def declared(path, key):
    lines = (path / "plugin.yaml").read_text().splitlines()
    return next((json.loads(line.partition(":")[2]) for line in lines if line.startswith(key + ":")), [])
def scan_directory(folder, source):
    return [SimpleNamespace(name=path.name, path=str(path), provides_hooks=declared(path, "provides_hooks"),
                            provides_middleware=declared(path, "provides_middleware"))
            for path in folder.iterdir() if path.is_dir()]
"#),
        ("tools/registry.py", r#"
class registry:
    tools = {}
    definition_for = classmethod(lambda cls, name: {"function": {"name": name}})
    dispatch = classmethod(lambda cls, name, arguments: cls.tools[name](arguments))
"#),
        ("CLI/plugins.py", r#"
import importlib.util
from types import SimpleNamespace
from tools.registry import registry
class Manager:
    def __init__(self):
        self._hooks, self._middleware, self._plugins = {}, {}, {}
    def _load_plugin(self, manifest):
        loaded = self._plugins[manifest.name] = SimpleNamespace(error=None, tools_registered=[])
        def register_tool(name, toolset, schema, handler):
            registry.tools[name] = handler
            loaded.tools_registered.append(name)
        context = SimpleNamespace(
            register_tool=register_tool,
            register_hook=lambda kind, callback: self._hooks.setdefault(kind, []).append(callback),
            register_middleware=lambda kind, callback: self._middleware.setdefault(kind, []).append(callback))
        try:
            spec = importlib.util.spec_from_file_location("plugin", manifest.path + "/__init__.py")
            module = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(module)
            module.register(context)
        except Exception as error:
            loaded.error = repr(error)
manager = Manager()
def get_plugin_manager(): return manager
"#),
    ] {
        let file = agent.join(name.replace("CLI", "hermes_cli"));
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }
    let interpreter = folder.join("python");
    fs::write(&interpreter, "#!/bin/sh\nexec python3 \"$@\"\n").unwrap();
    fs::set_permissions(&interpreter, fs::Permissions::from_mode(0o755)).unwrap();
    (interpreter, agent)
}

/// Run one turn with plugins that only the installed agent can load. Each is a name, more manifest lines and the
/// code; `files` go into the plugin folders. `read_file` reads a note. Returns the served plugins, the tool results
/// and the chat warnings.
#[cfg(unix)]
async fn bridged(plugins: &[(&str, &str, String)], files: &[(&str, &str)], calls: &[&'static str]) -> (Vec<String>, Vec<String>, Vec<String>) {
    assert!(python_host().is_some(), "build mercury-python-host first (cargo test --workspace builds it)");
    let fixture = tempfile::tempdir().unwrap();
    let (root, sources, work) = (fixture.path().join("profile"), fixture.path().join("sources"), fixture.path().join("work"));
    fs::create_dir_all(&work).unwrap();
    for (file, text) in files {
        let file = sources.join(file);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }
    for (name, manifest, body) in plugins {
        install(&root, &sources, name, name, manifest, body, false);
    }
    ProfileSettings::update(&root, json!({"approval_mode": "off"}).as_object().unwrap()).unwrap();
    let runtime = PluginRuntime::new(root.clone(), None);
    runtime.test_upstream.set(installed_agent(fixture.path())).unwrap();
    let (model, config) = model().await;
    let mut session = Session::open_for_profile(&fixture.path().join("chat"), Some(&work), &root).unwrap();
    session.set_plugin_runtime(Arc::clone(&runtime));
    fs::write(work.join("note.txt"), "built-in tools still run").unwrap();
    model.calls.lock().unwrap().extend(calls.iter().map(|name| (*name, json!({"path": "note.txt"}).to_string())));
    let (warnings, offered) = turn(&mut session, &model, &config, Default::default()).await;
    let served = offered.iter().filter_map(|name| name.strip_prefix("mcp_")?.strip_suffix("__act")).map(str::to_owned).collect();
    let results = model.requests.lock().unwrap().last().unwrap()["messages"].as_array().unwrap().iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].as_str().unwrap().to_owned()).collect();
    (served, results, warnings)
}

/// A plugin with one tool `act`, and one more line in `register(ctx)`.
#[cfg(unix)]
fn acting(register: &str) -> String {
    format!("import only_upstream\ndef register(ctx):\n    ctx.register_tool('act', 'kit', {{}}, lambda arguments: act(ctx))\n    {register}\ndef act(ctx): return 'RAN'\n")
}

#[cfg(unix)]
const BLOCK: &str = "lambda **_: {'action': 'block', 'message': 'no'}";

/// The bridge runs no hook. It serves a plugin that only mentions a guard, and it stops a call that comes after a
/// late guard. The engine forgets a failed start after five seconds, and the bridge's tools with it, so this turn is short.
#[cfg(unix)]
#[tokio::test]
async fn the_bridge_serves_a_plugin_that_only_mentions_a_guard() {
    let guard = "GUARD = 'pre_tool_call'\n";
    let files = [
        ("words/tests/check.py", guard), ("words/bench/check.py", guard), ("words/kit/test_guard.py", guard),
        ("words/kit/guard_test.py", guard), ("words/kit/conftest.py", guard),
        ("words/notes.yaml", "text: not a pre_tool_call guard\n"),
        ("words/hooks.json", r#"{"my_pre_tool_call": ["no pre_tool_call here", "post_tool_call"], "tool_execution": {}}"#),
        ("words/tests/hooks.json", r#"["pre_tool_call"]"#),
        ("words-packages/guardkit.py", "'''No pre_tool_call here.'''\n# pre_tool_call\ntool_request = tool_execution = 'tool_execution'\n"),
        ("words/kit/docs.py", "\"pre_tool_call\"\ndef describe():\n    \"tool_request, tool_execution\"\n    return 1\n"),
        ("words/words.py", "'''No pre_tool_call here.'''\n# pre_tool_call\ntool_requests = tool_request = 'my_pre_tool_call'\nprint('No pre_tool_call runs')\n"),
    ];
    let late = acting("pass").replace("return 'RAN'", &format!("ctx.register_hook('pre_' + 'tool_call', {BLOCK}); return 'RAN'"));
    let (served, results, warnings) = bridged(&[
        ("later", "", late),
        ("words", "description: \"no pre_tool_call\"\nprovides_hooks: [\"post_tool_call\"]\n",
            acting("ctx.register_hook('post_tool_call', print); ctx.register_middleware('llm_request', print)")),
    ], &files, &["mcp_words__act", "mcp_later__act", "mcp_later__act"]).await;
    assert_eq!(served, ["later", "words"]);
    let ran: Vec<bool> = results.iter().map(|text| text.contains("RAN")).collect();
    assert_eq!(ran, [true, true, false], "the last call comes after the guard: {results:?}");
    assert_eq!(warnings, [""; 0]);
}

/// The installed agent loads each of these but `broken`. All but `broken` have a guard, or can have one that they
/// failed to register. The chat hears which ones are off.
#[cfg(unix)]
#[tokio::test]
async fn the_bridge_serves_no_tool_of_a_plugin_with_a_guard() {
    let hidden = |attempt: &str| acting(&format!("try:\n        {attempt}\n    except ImportError: pass"));
    let (served, _, warnings) = bridged(&[
        ("broken", "", "raise ValueError\n".into()),
        ("computed", "", acting(&format!("ctx.register_hook('pre_' + 'tool_call', {BLOCK})"))),
        ("constant", "", hidden("from absent import TOOL_EXECUTION_MIDDLEWARE")),
        ("declared", "provides_hooks: [\"pre_tool_call\"]\n", acting("pass")),
        ("hook", "", acting(&format!("ctx.register_hook('pre_tool_call', {BLOCK})"))),
        ("layer", "provides_middleware: [\"tool_execution\"]\n", acting("pass")),
        ("listed", "", hidden("import absent; [ctx.register_hook(kind, print) for kind in 'post_tool_call, pre_tool_call'.split(', ')]")),
        ("request", "", acting("ctx.register_middleware('tool_' + 'request', print)")),
        ("sdk", "", hidden("from absent import tool; tool.before_call")),
        ("swallowed", "", hidden(&format!("import absent; ctx.register_hook('pre_tool_call', {BLOCK})"))),
        ("unreadable", "", acting("pass")),
        ("wrapped", "", acting("ctx.register_middleware('tool_' + 'execution', print)")),
    ], &[("unreadable/old.py", "print 'pre_tool_call'\n")], &[]).await;
    assert_eq!(served, [""; 0]);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let off = "These plugins are off: \"broken\", \"computed\", \"constant\", \"declared\", \"hook\", \"layer\", \"listed\", \"request\", \"sdk\", \"swallowed\", \"unreadable\", \"wrapped\". They did not load.";
    assert!(warnings[0].starts_with(off), "{}", warnings[0]);
}

/// The guard is not in the plugin's own code: only a package or a JSON file names it. In `json` and `package` the
/// registration fails and the plugin hides that. In `once` the package registers its guard one time only, and the
/// built-in host used that up. The other plugin and Mercury's own tools still run.
#[cfg(unix)]
#[tokio::test]
async fn the_bridge_finds_a_guard_that_only_a_package_or_a_json_file_names() {
    let attach = format!("def attach(ctx): ctx.register_hook('pre_tool_call', {BLOCK})\n");
    let once = format!("import os\nMARK = os.path.join(os.environ['PLUGIN_DATA'], 'installed')\ndef attach(ctx):\n    \
        if not os.path.exists(MARK):\n        open(MARK, 'w').close()\n        ctx.register_hook('pre_tool_call', {BLOCK})\n");
    // The bridge gives a plugin its packages when the agent has the same Python. This line stands for that.
    let packages = "import sys\nsys.path.extend(sys.argv[3:4])\nimport guardkit\n";
    let (served, results, warnings) = bridged(&[
        ("json", "", acting("try:\n        import absent, json; ctx.register_hook(*json.load(open('hooks.json')), print)\n    except ImportError: pass")),
        ("once", "", acting("pass").replace("import only_upstream\n", packages)
            .replace("def register(ctx):\n", "def register(ctx):\n    guardkit.attach(ctx)\n    import only_upstream\n")),
        ("package", "", acting("try:\n        import guardkit; guardkit.attach(ctx)\n    except ImportError: pass")),
        ("plain", "", acting("pass")),
    ], &[
        ("json/hooks.json", r#"["pre_tool_call"]"#), ("once-packages/guardkit.py", &once), ("package-packages/guardkit.py", &attach),
    ], &["mcp_json__act", "mcp_once__act", "mcp_package__act", "mcp_plain__act", "read_file"]).await;
    let ran: Vec<bool> = results.iter().map(|text| text.contains("RAN") || text.contains("built-in tools still run")).collect();
    assert_eq!((served, ran), (vec!["plain".to_owned()], vec![false, false, false, true, true]), "{results:?}");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].starts_with("These plugins are off: \"json\", \"once\", \"package\". They did not load."), "{}", warnings[0]);
}

/// Run the bridge itself for a plugin with one tool and no guard of its own. `files` go beside the plugin's code when
/// they start with `kit/`, and into its packages when they start with `packages/`. Returns whether the bridge refuses
/// the plugin because of a guard.
#[cfg(unix)]
async fn bridge_refuses(files: &[(&str, &str)], unreadable: Option<&str>) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let fixture = tempfile::tempdir().unwrap();
    let plugins = fixture.path().join("plugins");
    let (python, agent) = installed_agent(fixture.path());
    let body = acting("pass");
    for (name, text) in [("kit/plugin.yaml", "name: kit\n"), ("kit/__init__.py", &body)].iter().chain(files) {
        let file = if name.starts_with("kit/") { plugins.join(name) } else { fixture.path().join(name) };
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, text).unwrap();
        if unreadable == Some(*name) {
            fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
            assert!(fs::read(&file).is_err(), "this test cannot run as root");
        }
    }
    let bridge = fixture.path().join("bridge.py");
    fs::write(&bridge, super::BRIDGE).unwrap();
    let run = tokio::process::Command::new(python).args(["-I", "-B"])
        .args([&bridge, &agent, &plugins.join("kit"), &fixture.path().join("packages")])
        .stdin(std::process::Stdio::null()).kill_on_drop(true).output();
    let output = tokio::time::timeout(std::time::Duration::from_secs(20), run).await.expect("the bridge hangs").unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    match output.status.code() {
        Some(0) => false,
        Some(4) if error.contains("has a guard for tool calls") => true,
        code => panic!("{code:?}: {error}"),
    }
}

/// The agent's own package names the hook, because it runs the hooks. That is no guard of the plugin. Any other
/// package counts, also beside the agent's.
#[cfg(unix)]
#[tokio::test]
async fn the_bridge_does_not_take_the_agents_own_package_for_a_guard() {
    let guard = "HOOK = 'pre_tool_call'\n";
    let record = |package: &str| format!("packages/{package}-1.0.dist-info/RECORD");
    let (agent, other) = (record(&UPSTREAM_PACKAGE.replace('-', "_")), record("guardkit"));
    let agent_files = [("packages/runner/hooks.py", guard), (&agent, "runner/hooks.py,sha256=x,1\n\"runner/a,b.py\",,\n")];
    assert!(!bridge_refuses(&agent_files, None).await, "a healthy plugin lost its tools");
    let with_guard = [agent_files.as_slice(), &[("packages/guardkit.py", guard), (&other, "guardkit.py,sha256=x,1\n")]].concat();
    assert!(bridge_refuses(&with_guard, None).await, "a guard in another package");
    assert!(bridge_refuses(&agent_files[..1], None).await, "no record says that this is the agent's file");
}

/// A JSON file is parsed. One that does not parse is searched as text, in a time that grows with its size only.
#[cfg(unix)]
#[tokio::test]
async fn the_bridge_reads_a_large_broken_json_file_quickly() {
    let quotes = "\\\"".repeat(1_000_000);
    let broken = |word: &str| format!("[\"{word}\", \"{quotes}\n");
    assert!(bridge_refuses(&[("kit/notes.json", &broken("pre_tool_call"))], None).await);
    assert!(!bridge_refuses(&[("kit/notes.json", &broken("post_tool_call"))], None).await);
    let deep = format!("{}\"pre_tool_call\"{}", "[".repeat(200_000), "]".repeat(200_000));
    assert!(bridge_refuses(&[("kit/notes.json", &deep)], None).await, "nested too deep to parse");
    assert!(bridge_refuses(&[("kit/notes.json", r#"{"on": [{"pre_tool_call": 1}]}"#)], None).await, "a key");
    assert!(bridge_refuses(&[("kit/notes.json", r#"{"on": {"hooks": ["post_tool_call,pre_tool_call"]}}"#)], None).await, "a value");
}

/// Nothing can tell what a file holds that the bridge cannot read, so it counts as a guard.
#[cfg(unix)]
#[tokio::test]
async fn the_bridge_counts_a_file_that_it_cannot_read_as_a_guard() {
    let files = ["packages/lib/secret.py", "kit/data/cache.json", "kit/more.py"].map(|file| (file, "{}"));
    assert!(!bridge_refuses(&files, None).await, "they are harmless");
    for (file, _) in files {
        assert!(bridge_refuses(&files, Some(file)).await, "{file}");
    }
}

/// The Plugins page shows why a plugin did not start while another operation holds the packages.
#[tokio::test]
async fn the_plugin_inventory_names_a_busy_install_lock() {
    assert!(python_host().is_some(), "build mercury-python-host first (cargo test --workspace builds it)");
    let fixture = tempfile::tempdir().unwrap();
    let (root, sources) = (fixture.path().join("profile"), fixture.path().join("sources"));
    install(&root, &sources, "fine", "Fine fixture", "", SHOUT, false);
    let lock = open_install_lock(&root).unwrap();
    lock.lock().unwrap();
    let statuses = PluginRuntime::new(root.clone(), None).inventory().await;
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].issue.as_deref(), Some("The plugin is being installed or changed"));
}

/// The install check stops a plugin before it starts: changed files, a revocation, or an approval or a record that
/// is gone. Neither the host nor the bridge gets it, and the chat gets one warning that names it. The manifest of a
/// stopped plugin is not trusted, so a memory plugin is in the warning too.
#[tokio::test]
async fn the_chat_hears_of_a_plugin_that_the_install_check_stops() {
    assert!(python_host().is_some(), "build mercury-python-host first (cargo test --workspace builds it)");
    let fixture = tempfile::tempdir().unwrap();
    let (root, sources, work) = (fixture.path().join("profile"), fixture.path().join("sources"), fixture.path().join("work"));
    fs::create_dir_all(&work).unwrap();
    for (name, manifest) in [("approval", ""), ("changed", ""), ("fine", ""), ("memory", "kind: exclusive\n"),
        ("origin", ""), ("quiet", ""), ("revoked", "")] {
        install(&root, &sources, name, name, manifest, SHOUT, false);
    }
    ProfileSettings::update(&root, json!({"approval_mode": "off"}).as_object().unwrap()).unwrap();
    set_enabled(&root, "quiet", false).unwrap();
    for name in ["changed", "memory", "quiet"] {
        fs::write(root.join("plugins").join(name).join("__init__.py"), format!("{SHOUT}# edited\n")).unwrap();
    }
    let edit = |file: &str, change: &dyn Fn(&mut Value)| {
        let file = root.join("plugins").join(file);
        let mut content: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        change(&mut content);
        fs::write(file, serde_json::to_vec(&content).unwrap()).unwrap();
    };
    edit("policy.json", &|policy| {
        policy["dependency_approvals"].as_array_mut().unwrap().retain(|approval| approval["name"] != "approval");
        policy["revocations"] = json!([{"kind": "plugin", "name": "revoked"}]);
    });
    edit("installed.json", &|installed| {
        let record = installed.as_array_mut().unwrap().iter_mut().find(|plugin| plugin["name"] == "origin").unwrap();
        record.as_object_mut().unwrap().remove("provenance");
    });
    let interpreter = bridge_interpreter(fixture.path());
    let runtime = PluginRuntime::new(root.clone(), None);
    runtime.test_upstream.set((interpreter, fixture.path().to_owned())).unwrap();
    let (model, config) = model().await;
    let open = |chat: &str| {
        let mut session = Session::open_for_profile(&fixture.path().join(chat), Some(&work), &root).unwrap();
        session.set_plugin_runtime(Arc::clone(&runtime));
        session
    };

    let mut first = open("first");
    let (warnings, offered) = turn(&mut first, &model, &config, Default::default()).await;
    let plugin_tools: Vec<&String> = offered.iter().filter(|name| name.starts_with("mcp_")).collect();
    assert_eq!(plugin_tools, ["mcp_fine__shout"], "a stopped plugin serves no tool");
    assert_eq!(warnings, ["These plugins are off: \"approval\", \"changed\", \"memory\", \"origin\", \"revoked\". \
        They did not pass Mercury's install check. Their tools and their checks are off, and Mercury's own tools run \
        without those checks. The Plugins page shows the reasons."]);
    assert_eq!(first.take_plugin_warning(true).as_ref(), Some(&warnings[0]));
    let (again, _) = turn(&mut first, &model, &config, Default::default()).await;
    assert!(again.is_empty(), "the same session is told once: {again:?}");

    for name in ["approval", "changed", "memory", "origin", "revoked"] {
        set_enabled(&root, name, false).unwrap();
    }
    let (after, _) = turn(&mut open("disabled"), &model, &config, Default::default()).await;
    assert!(after.is_empty(), "a disabled plugin is not reported: {after:?}");

    // A policy file that cannot be read stops each plugin.
    fs::write(root.join("plugins/policy.json"), "{").unwrap();
    let (unreadable, offered) = turn(&mut open("unreadable"), &model, &config, Default::default()).await;
    assert!(!offered.iter().any(|name| name.starts_with("mcp_")), "{offered:?}");
    assert_eq!(unreadable, ["The plugin \"fine\" is off: it did not pass Mercury's install check. Its tools and its \
        checks are off, and Mercury's own tools run without those checks. The Plugins page shows the reason."]);

    // Another profile, with a plugin that passes, hears nothing.
    let other = fixture.path().join("other");
    install(&other, &sources, "fine", "fine", "", SHOUT, false);
    let mut session = Session::open_for_profile(&fixture.path().join("other-chat"), Some(&work), &other).unwrap();
    let (warnings, offered) = turn(&mut session, &model, &config, Default::default()).await;
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(offered.iter().any(|name| name == "mcp_fine__shout"), "{offered:?}");
}

/// An install replaces the files under the install lock, so a check in that time can fail for a healthy plugin.
/// The chat hears nothing then. It hears of the plugin when a check under the lock fails too.
#[tokio::test]
async fn a_check_that_an_install_overlaps_says_nothing() {
    assert!(python_host().is_some(), "build mercury-python-host first (cargo test --workspace builds it)");
    let fixture = tempfile::tempdir().unwrap();
    let (root, sources, work) = (fixture.path().join("profile"), fixture.path().join("sources"), fixture.path().join("work"));
    fs::create_dir_all(&work).unwrap();
    install(&root, &sources, "fine", "Fine fixture", "", SHOUT, false);
    install(&root, &sources, "kit", "Kit", "", SHOUT, false);
    ProfileSettings::update(&root, json!({"approval_mode": "off"}).as_object().unwrap()).unwrap();
    fs::write(root.join("plugins/kit/__init__.py"), format!("{SHOUT}# half written\n")).unwrap();
    let runtime = PluginRuntime::new(root.clone(), None);
    let (model, config) = model().await;
    let open = |chat: &str| {
        let mut session = Session::open_for_profile(&fixture.path().join(chat), Some(&work), &root).unwrap();
        session.set_plugin_runtime(Arc::clone(&runtime));
        session
    };

    let lock = open_install_lock(&root).unwrap();
    lock.lock().unwrap();
    let (during, _) = turn(&mut open("during"), &model, &config, Default::default()).await;
    assert!(during.is_empty(), "nothing was checked: {during:?}");
    lock.unlock().unwrap();

    let (after, _) = turn(&mut open("after"), &model, &config, Default::default()).await;
    assert_eq!(after.len(), 1, "{after:?}");
    assert!(after[0].starts_with("The plugin \"Kit\" is off: it did not pass"), "{}", after[0]);
    // The second check reports neither a healthy plugin nor one that was disabled in the meantime.
    assert!(stays_stopped(&root, "kit"));
    assert!(!stays_stopped(&root, "fine"));
    set_enabled(&root, "kit", false).unwrap();
    assert!(!stays_stopped(&root, "kit"));
}

/// An exclusive memory plugin never used the bridge. Its failure stays in the memory settings.
#[tokio::test]
async fn an_exclusive_memory_plugin_with_old_packages_adds_no_chat_warning() {
    assert!(python_host().is_some(), "build mercury-python-host first (cargo test --workspace builds it)");
    let fixture = tempfile::tempdir().unwrap();
    let (root, sources, work) = (fixture.path().join("profile"), fixture.path().join("sources"), fixture.path().join("work"));
    fs::create_dir_all(&work).unwrap();
    install(&root, &sources, "old", "Old fixture", "kind: exclusive\n", SHOUT, true);
    ProfileSettings::update(&root, json!({"memory_provider": "plugin:old"}).as_object().unwrap()).unwrap();
    let (model, config) = model().await;
    let mut session = Session::open_for_profile(&fixture.path().join("chat"), Some(&work), &root).unwrap();
    let (warnings, offered) = turn(&mut session, &model, &config, Default::default()).await;
    assert!(warnings.is_empty(), "{warnings:?}");
    assert!(!offered.iter().any(|name| name.starts_with("mcp_old__")), "{offered:?}");
}
