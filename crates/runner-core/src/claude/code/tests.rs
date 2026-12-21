use std::os::unix::fs::PermissionsExt;
use std::sync::Mutex;

use rig_core::completion::CompletionRequest;
use rig_core::providers::auth::AuthContext;
use rig_core::test_utils::{MockHttpResponse, SequencedHttpClient};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::event::{Event, Live};
use crate::model::{Heard, Reply, RunModel};
use crate::{Provider, RejectedToken, Tokens, claude};

const FABLE: &str = "claude-fable-5-2";

struct Fixed;

impl Tokens for Fixed {
    async fn access_token(
        &self,
        provider: Provider,
        rejected: Option<RejectedToken>,
    ) -> anyhow::Result<AuthContext> {
        assert_eq!(provider, Provider::Claude);
        let token = if let Some(rejected) = rejected {
            assert!(rejected.matches("fake-token"));
            "fake-refreshed"
        } else {
            "fake-token"
        };
        Ok(AuthContext {
            api_key: token.to_owned().into(),
            account_id: None,
            api_base: None,
        })
    }
}

fn model(home: &Path, program: Option<PathBuf>) -> RunModel<Fixed> {
    RunModel {
        tokens: Fixed,
        http: DynHttpClient::new(Local {
            http: DynHttpClient::new(SequencedHttpClient::default()),
            home: home.to_owned(),
            program: Program::Test(program),
            profile: None,
        }),
        model: FABLE.into(),
        effort: Some("high".into()),
        run_id: "test".into(),
    }
}

fn script(home: &Path, text: &str) -> PathBuf {
    let path = home.join("claude");
    std::fs::write(&path, text).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}

#[test]
fn discovery_follows_the_installer_symlink_and_rechecks_after_an_update() {
    let folder = tempfile::tempdir().unwrap();
    let home = folder.path();
    let link = home.join(".local/bin/claude");
    let version = home.join(".local/share/claude/versions/2.1.348");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::fs::create_dir_all(version.parent().unwrap()).unwrap();
    let lookup = || find_program([PathBuf::from("claude"), link.clone()]);
    assert!(lookup().unwrap_err().to_string().contains("Could not find"));
    std::os::unix::fs::symlink(&version, &link).unwrap();
    assert!(lookup().unwrap_err().to_string().contains("permissions"));
    std::fs::write(&version, "#!/bin/sh\nexit 0\n").unwrap();
    assert!(lookup().is_err());
    std::fs::set_permissions(&version, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(lookup().unwrap(), link);
}

// A stand-in for the SDK subprocess, including a control request before
// initialize completes. No computer's CLI, credentials or network are used.
const SCRIPT: &str = r#"#!/usr/bin/python3
import json, os, sys, time
def send(**msg): print(json.dumps(msg), flush=True)
def event(kind, **fields): send(type='stream_event', event=dict(type=kind, **fields))
def read(): return json.loads(input())
args = sys.argv[1:]
assert os.getcwd() == os.environ['HOME'] == os.environ['CLAUDE_CONFIG_DIR']
assert not any(k in os.environ for k in ['ANTHROPIC_API_KEY','CLAUDE_CODE_OAUTH_TOKEN','ANTHROPIC_BASE_URL'])
token = os.read(int(os.environ['CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR']), 4096).decode()
assert token in ['fake-token', 'fake-refreshed'] and token not in repr(args) + repr(os.environ)
assert '--model=claude-fable-5-2' in args and '--no-session-persistence' in args
assert '--restricted' in args and '--strict-mcp-config' in args and '--setting-sources=' in args
assert '--permission-mode=dontAsk' in args and '--disable-slash-commands' in args
assert open(args[args.index('--system-prompt-file') + 1]).read() == 'private instructions'
assert 'private instructions' not in repr(args)
assert read()['request']['subtype'] == 'initialize'
review = '--json-schema' in args
if review:
    assert '--tools=' in args and '--mcp-config' not in args and '--allowedTools=StructuredOutput' in args
    assert json.loads(args[args.index('--json-schema') + 1])['type'] == 'object'
else:
    assert '--effort=high' in args and '--tools=' in args and 'WebSearch' not in repr(args)
    send(type='control_request',request_id='list',request={'subtype':'mcp_message','server_name':'gratefulagents','message':{'id':2,'method':'tools/list'}})
    rpc = read()['response']['response']['mcp_response']
    tools = {t['name']: t['inputSchema'] for t in rpc['result']['tools']}
    assert rpc['id'] == 2 and 'shell' in tools and tools['web_search']['required'] == ['query']
send(type='control_response', response={'request_id':'init','subtype':'success'})
prompt = read()['message']['content'][-1]['text']
model = 'claude-sonnet-4-6' if prompt == 'wrong' else 'claude-fable-5-2'
send(type='system',subtype='init',model=model,apiKeySource='none')
if prompt == 'refresh' and token == 'fake-token':
    send(type='result', subtype='success', is_error=True, api_error_status=401, result='private-token')
    sys.exit()
if prompt == 'restricted':
    send(type='result', subtype='success', is_error=True, api_error_status=400, result='model not available private-token')
    sys.exit()
if review:
    send(type='result',subtype='success',is_error=prompt=='bad',structured_output={'decision':'ask','reason':'check'},usage={'input_tokens':4,'output_tokens':2})
    sys.exit()
def start(): event('message_start', message={'type':'message','model':model,'id':'m','role':'assistant','content':[],'usage':{'input_tokens':42}})
def stop(reason):
    event('content_block_stop',index=0)
    event('message_delta',delta={'stop_reason':reason},usage={'output_tokens':5})
    event('message_stop')
start()
if prompt in ['tool','unknown','search','hosted','cut off']:
    tool = {'tool':'mcp__gratefulagents__shell','unknown':'Bash','search':'mcp__gratefulagents__web_search','hosted':'WebSearch','cut off':'mcp__gratefulagents__shell'}[prompt]
    event('content_block_start',index=0,content_block={'type':'tool_use','id':'tool-1','name':tool,'input':{}})
    args = {'query':'test'} if prompt == 'search' else {'command':'pwd'}
    event('content_block_delta',index=0,delta={'type':'input_json_delta','partial_json':json.dumps(args)})
    stop('tool_use' if prompt != 'cut off' else 'max_tokens')
    sys.exit()
event('content_block_start',index=0,content_block={'type':'text','text':''})
event('content_block_delta',index=0,delta={'type':'text_delta','text':'Hello!'})
if prompt == 'wait': time.sleep(30)
send(type='assistant',message={'content':[{'type':'text','text':'duplicate'}]})
stop('end_turn')
send(type='result',subtype='success',is_error=prompt=='failed',result='private error text')
"#;

fn request<T>(model: &RunModel<T>, prompt: &str) -> CompletionRequest {
    model.configure(
        CompletionRequest::new(prompt.to_owned())
            .preamble("private instructions")
            .tools(crate::tools::Tools::builtins(true)),
        &[],
    )
}

// Stand in for the CLI's own account store. A test can change the reported
// account between login and the next command, without changing process env.
const PROFILE_SCRIPT: &str = r#"#!/usr/bin/python3 -B
import fcntl, json, os, select, sys, time
from pathlib import Path
root = Path(__file__).resolve().parent
config = root / 'app home' / 'claude-code'
cwd = Path.cwd()
args = sys.argv[1:]
assert os.environ['HOME'] == os.environ['CLAUDE_CONFIG_DIR'] == str(config)
assert os.environ['TMPDIR'] == str(cwd)
assert not any(k.startswith(('ANTHROPIC_', 'CLAUDE_CODE_OAUTH_')) for k in os.environ)
state = json.loads((root / 'fixture').read_text())
def send(**data): print(json.dumps(data), flush=True)
def read(): return json.loads(input())
def record(what):
    with (root / 'calls').open('a') as log: print(what, file=log)
if args[0] == 'auth':
    assert cwd == config
    record(args[1])
    if state.get('wait') == args[1]:
        lock = (root / 'lock').open('w')
        fcntl.flock(lock, fcntl.LOCK_EX)
        (root / 'ready').touch()
        time.sleep(30)
    if args == ['auth', 'login', '--claudeai']:
        assert not select.select([sys.stdin], [], [], 0)[0]
        print('private callback state')
    elif args == ['auth', 'status', '--json']:
        status = dict(loggedIn=True, authMethod='claude.ai', apiProvider='firstParty',
                      email='tester+cli@example.invalid', orgName='private org')
        status.update(state.get('status', {}))
        if state.get('malformed'): print('private garbage')
        else: send(**status)
    else:
        assert args == ['auth', 'logout']
    sys.exit(int(state.get('fail') == args[1]))
assert cwd.parent == config and '--restricted' in args and '--setting-sources=' in args
assert '--no-session-persistence' in args and '--strict-mcp-config' in args
with (root / 'workdirs').open('a') as log: print(cwd.name, file=log)
def control(method, payload):
    msg = read()
    assert msg['type'] == 'control_request' and msg['request']['subtype'] == method
    if method == 'get_usage': assert msg['request']['skip_behaviors'] is True
    record(method)
    send(type='control_response', response=dict(request_id='unrelated', subtype='error'))
    send(type='control_response', response=dict(request_id=msg['request_id'], subtype='success', response=payload))
model = 'claude-fable-5-2'
turn = '--model='+model in args
if not turn: assert '--tools=' in args and '--system-prompt-file' not in args
control('initialize', dict(account=state.get('account', {'apiProvider':'firstParty','apiKeySource':'none'}), models=[
    dict(value='default', resolvedModel=model, description='Fable 5.2 · tier', supportsEffort=True,
         supportsAdaptiveThinking=True, supportedEffortLevels=['high','max']),
    dict(value=model), dict(value='sonnet'), dict(value='claude-invalid/id'),
    dict(value='claude-disabled', disabled=True),
    dict(value='claude-sonnet-4-6', displayName='Claude Sonnet 4.6')]))
if not turn:
    control('get_usage', state.get('usage', {}))
    sys.exit()
assert (cwd / 'instructions').read_text() == 'private instructions'
assert '--effort=high' in args
prompt = read()['message']['content'][-1]['text']
record('prompt')
send(type='system',subtype='init',model=model,apiKeySource='none')
if prompt == 'expired':
    send(type='result',subtype='success',is_error=True,api_error_status=401,result='private error')
    sys.exit()
def event(kind, **fields): send(type='stream_event', event=dict(type=kind, **fields))
event('message_start', message=dict(type='message',model=model,id='m',role='assistant',content=[],usage={'input_tokens':42}))
event('content_block_start',index=0,content_block=dict(type='text',text=''))
event('content_block_delta',index=0,delta=dict(type='text_delta',text='Hello!'))
if prompt == 'wait': time.sleep(30)
event('content_block_stop',index=0)
event('message_delta',delta={'stop_reason':'end_turn'},usage={'output_tokens':5})
send(type='result',subtype='success',is_error=False)
"#;

fn fixture(root: &Path, state: Value) {
    std::fs::write(root.join("fixture"), state.to_string()).unwrap();
}

fn fake_profile(root: &Path) -> Profile {
    fixture(root, json!({}));
    Profile::with_program(&root.join("app home"), Some(script(root, PROFILE_SCRIPT)))
}

fn assert_workdirs_removed(root: &Path) {
    let config = root.join("app home/claude-code");
    let dirs = std::fs::read_to_string(root.join("workdirs")).unwrap();
    for name in dirs.lines() {
        assert!(!config.join(name).exists());
    }
}

#[tokio::test]
async fn dedicated_login_uses_one_physical_config_and_marks_only_verified_accounts() {
    let home = tempfile::tempdir_in(".").unwrap();
    let root = home.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("app home")).unwrap();
    std::os::unix::fs::symlink("app home", root.join("alias")).unwrap();
    let relative = Path::new(root.file_name().unwrap()).join("alias");
    let profile = Profile::with_program(&relative, Some(script(&root, PROFILE_SCRIPT)));
    assert!(!profile.active());
    assert!(profile.account_label().await.is_err());
    assert!(profile.models().await.is_err());
    assert!(!root.join("calls").exists());
    for bad in [
        json!({"fail":"login"}),
        json!({"fail":"status"}),
        json!({"malformed":true}),
        json!({"status":{"loggedIn":false}}),
        json!({"status":{"authMethod":"console"}}),
        json!({"status":{"apiProvider":"bedrock"}}),
        json!({"status":{"apiKeySource":"/login managed key"}}),
    ] {
        fixture(&root, bad);
        let err = profile.sign_in().await.unwrap_err();
        assert!(!format!("{err:#}").contains("private"));
        assert!(!profile.active());
    }
    fixture(&root, json!({}));
    profile.sign_in().await.unwrap();
    let key = profile.fingerprint().unwrap();
    assert!(profile.active());
    let dir = root.join("app home/claude-code");
    let mode = |p: &Path| p.metadata().unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(&dir.join("signed-in")), 0o600);
    assert_eq!(
        profile.account_label().await.unwrap().as_deref(),
        Some("tester+cli@example.invalid")
    );
    assert_eq!(profile.models().await.unwrap()[0].id, FABLE);
    fixture(&root, json!({"fail":"logout"}));
    assert!(profile.sign_out().await.is_err());
    assert!(profile.fingerprint().unwrap() == key);
    fixture(&root, json!({}));
    profile.sign_out().await.unwrap();
    assert!(!profile.active());
    assert!(profile.fingerprint().is_err());
    profile.sign_in().await.unwrap();
    assert!(profile.fingerprint().unwrap() != key);
}

#[tokio::test]
async fn account_label_only_returns_a_safe_email_from_a_valid_subscription() {
    let home = tempfile::tempdir().unwrap();
    let profile = fake_profile(home.path());
    profile.sign_in().await.unwrap();
    for email in [
        json!(null),
        json!(42),
        json!(""),
        json!("a@example.org\nprivate"),
        json!("email: a@example.org"),
        json!("a@b@example.org"),
        json!("not an email"),
        json!(format!("{}@example.org", "x".repeat(256))),
    ] {
        fixture(home.path(), json!({"status":{"email":email}}));
        assert!(profile.account_label().await.unwrap().is_none());
    }
    fixture(
        home.path(),
        json!({"status":{"apiKeySource":"apiKeyHelper"}}),
    );
    let err = profile.account_label().await.unwrap_err();
    assert!(!format!("{err:#}").contains("example.invalid"));
    assert!(profile.models().await.is_err());
    assert!(profile.limits().await.is_err());
    assert!(
        !std::fs::read_to_string(home.path().join("calls"))
            .unwrap()
            .contains("initialize")
    );
}

#[tokio::test]
async fn metadata_needs_no_turn_and_reads_only_available_plan_windows() {
    let home = tempfile::tempdir().unwrap();
    let profile = fake_profile(home.path());
    profile.sign_in().await.unwrap();
    let models = profile.models().await.unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, FABLE);
    assert_eq!(models[0].name, "Claude Fable 5.2");
    assert!(!models[0].thinking_budget);
    assert_eq!(
        models[0]
            .levels
            .iter()
            .map(|l| l.effort.as_str())
            .collect::<Vec<_>>(),
        ["high", "max"]
    );
    assert_eq!(models[1].name, "Claude Sonnet 4.6");
    fixture(
        home.path(),
        json!({"usage":{"rate_limits_available":true,"rate_limits":{
            "five_hour":{"utilization":0.5,"resets_at":"2030-01-01T00:00:00Z"},
            "seven_day":{"utilization":100,"utilization_precise":99.9,"resets_at":null},
            "seven_day_opus":{"utilization":50}
        }}}),
    );
    let limits = profile.limits().await.unwrap();
    assert!(limits.reached);
    assert_eq!(limits.windows.len(), 2);
    assert_eq!(limits.windows[0].minutes, Some(300));
    assert_eq!(limits.windows[0].used_percent, 0.5);
    assert_eq!(limits.windows[0].resets_at, Some(1893456000));
    assert_eq!(limits.windows[1].minutes, Some(10080));
    assert_eq!(limits.windows[1].used_percent, 100.0);
    assert_eq!(limits.windows[1].resets_at, None);
    assert_eq!(
        std::fs::read_to_string(home.path().join("calls")).unwrap(),
        "login\nstatus\nstatus\ninitialize\nstatus\ninitialize\nget_usage\n"
    );
    for usage in [
        json!({"rate_limits":null}),
        json!({"rate_limits_available":false,"rate_limits":{"five_hour":{"utilization":0}}}),
        json!({"rate_limits":{"seven_day":{"utilization":"bad"}}}),
    ] {
        fixture(home.path(), json!({"usage":usage}));
        assert!(profile.limits().await.is_err());
    }
    assert!(profile.active());
    assert_workdirs_removed(home.path());
}

#[tokio::test]
async fn cancelling_login_or_verification_stops_the_child_without_a_marker() {
    for step in ["login", "status"] {
        let home = tempfile::tempdir().unwrap();
        let profile = fake_profile(home.path());
        fixture(home.path(), json!({"wait":step}));
        let pending = profile.clone();
        let work = tokio::spawn(async move { pending.sign_in().await });
        tokio::time::timeout(Duration::from_secs(5), async {
            while !home.path().join("ready").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            work.abort();
            assert!(work.await.unwrap_err().is_cancelled());
            let lock = std::fs::File::open(home.path().join("lock")).unwrap();
            while lock.try_lock().is_err() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(!profile.active());
    }
}

impl Tokens for Profile {
    fn claude_profile(&self) -> Option<&Profile> {
        Some(self)
    }

    async fn access_token(
        &self,
        _: Provider,
        _: Option<RejectedToken>,
    ) -> anyhow::Result<AuthContext> {
        panic!("a CLI profile must never export or refresh a token")
    }
}

#[tokio::test]
async fn profile_inference_requires_current_subscription_and_exports_no_token() {
    let home = tempfile::tempdir().unwrap();
    let mock = SequencedHttpClient::default();
    let model = RunModel {
        tokens: fake_profile(home.path()),
        http: DynHttpClient::new(mock.clone()),
        model: FABLE.into(),
        effort: Some("high".into()),
        run_id: "test".into(),
    };
    model.tokens.sign_in().await.unwrap();
    let cancel = CancellationToken::new();
    let ask = |prompt| model.ask(request(&model, prompt), &cancel, |_| {});
    let reply = ask("hello").await.unwrap();
    assert!(
        matches!(reply, Reply::Whole { turn: Event::Assistant { text, .. }, .. } if text == "Hello!")
    );
    let err = ask("expired").await.err().unwrap();
    assert!(err.to_string().contains("Sign in again"));
    assert!(!format!("{err:#}").contains("private"));
    let stop = CancellationToken::new();
    let asked = model.ask(request(&model, "wait"), &stop, |heard| {
        if matches!(heard, Heard::Live(Live::Text(_))) {
            stop.cancel();
        }
    });
    let reply = tokio::time::timeout(Duration::from_secs(5), asked)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(reply, Reply::Stopped(text) if text == "Hello!"));
    for bad in [
        json!({"status":{"apiKeySource":"ANTHROPIC_API_KEY"}}),
        json!({"account":{"apiKeySource":"/login managed key"}}),
        json!({"account":{"apiProvider":"vertex"}}),
    ] {
        fixture(home.path(), bad);
        let err = ask("refused").await.err().unwrap();
        assert!(err.to_string().contains("subscription sign-in"));
    }
    fixture(home.path(), json!({}));
    model.tokens.sign_out().await.unwrap();
    assert!(ask("signed out").await.is_err());
    let calls = std::fs::read_to_string(home.path().join("calls")).unwrap();
    assert_eq!(calls.matches("prompt").count(), 3);
    assert!(calls.ends_with("logout\n"));
    assert!(mock.requests().is_empty());
    assert_workdirs_removed(home.path());
}

#[tokio::test]
async fn fable_uses_the_subscription_and_hands_off_complete_calls_only() {
    let home = tempfile::tempdir().unwrap();
    let model = model(home.path(), Some(script(home.path(), SCRIPT)));
    let cancel = CancellationToken::new();
    for prompt in ["hello", "refresh", "tool", "search"] {
        let live = Mutex::new(String::new());
        let searches = Mutex::new(0);
        let reply = model
            .ask(request(&model, prompt), &cancel, |item| match item {
                Heard::Live(Live::Text(t)) => live.lock().unwrap().push_str(&t),
                Heard::Browsed(_) => *searches.lock().unwrap() += 1,
                _ => {}
            })
            .await
            .unwrap();
        let Reply::Whole {
            turn: Event::Assistant {
                text, calls, usage, ..
            },
            cut_off,
        } = reply
        else {
            panic!()
        };
        assert!(cut_off.is_empty());
        assert_eq!((usage.input_tokens, usage.output_tokens), (42, 5));
        assert_eq!(searches.into_inner().unwrap(), 0);
        if prompt == "search" {
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].name, "web_search");
            assert_eq!(calls[0].arguments, json!({"query":"test"}));
        } else if prompt == "tool" {
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].name, "shell");
            assert_eq!(calls[0].arguments, json!({"command":"pwd"}));
        } else {
            assert_eq!(text, "Hello!");
            assert_eq!(live.into_inner().unwrap(), text);
            assert!(calls.is_empty());
        }
        assert_eq!(home.path().read_dir().unwrap().count(), 1);
    }
}

#[tokio::test]
async fn only_successful_structured_reviews_count() {
    let home = tempfile::tempdir().unwrap();
    let model = model(home.path(), Some(script(home.path(), SCRIPT)));
    let cancel = CancellationToken::new();
    for prompt in ["good", "bad"] {
        let request = claude::messages::review(
            CompletionRequest::new(prompt).preamble("private instructions"),
            json!({"type":"object"}),
        );
        let reply = model.ask(request, &cancel, |_| {}).await;
        if prompt == "bad" {
            assert!(reply.is_err());
        } else {
            let Reply::Whole {
                turn: Event::Assistant { text, calls, .. },
                ..
            } = reply.unwrap()
            else {
                panic!()
            };
            assert_eq!(
                serde_json::from_str::<Value>(&text).unwrap()["decision"],
                "ask"
            );
            assert!(calls.is_empty());
        }
    }
}

#[tokio::test]
async fn no_model_or_direct_api_fallback_and_no_private_error_text() {
    let home = tempfile::tempdir().unwrap();
    let cancel = CancellationToken::new();
    let missing = model(home.path(), None);
    let error = missing
        .ask(request(&missing, "hello"), &cancel, |_| {})
        .await
        .err()
        .unwrap();
    assert!(error.to_string().contains("Install Claude Code"), "{error}");
    let model = model(home.path(), Some(script(home.path(), SCRIPT)));
    for prompt in [
        "wrong",
        "unknown",
        "hosted",
        "failed",
        "cut off",
        "restricted",
    ] {
        let err = model
            .ask(request(&model, prompt), &cancel, |_| {})
            .await
            .err()
            .expect(prompt);
        let text = format!("{err:#}");
        assert!(!text.contains("private"));
        if prompt == "wrong" {
            assert!(text.contains("selected model"), "{text}");
        }
        if prompt == "restricted" {
            assert!(text.contains("unavailable"), "{text}");
        }
    }
}

#[tokio::test]
async fn stop_drops_the_client_while_the_text_is_still_streaming() {
    let home = tempfile::tempdir().unwrap();
    let model = model(home.path(), Some(script(home.path(), SCRIPT)));
    let cancel = CancellationToken::new();
    let asked = model.ask(request(&model, "wait"), &cancel, |heard| {
        if matches!(heard, Heard::Live(Live::Text(_))) {
            cancel.cancel();
        }
    });
    let reply = tokio::time::timeout(Duration::from_secs(5), asked)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(reply, Reply::Stopped(text) if text == "Hello!"));
    assert_eq!(home.path().read_dir().unwrap().count(), 1);
}

#[tokio::test]
async fn chatgpt_streams_and_claude_discovery_do_not_need_the_cli() {
    let mock = SequencedHttpClient::new([
        MockHttpResponse::success("{}"),
        MockHttpResponse::success_typed("data: hi\n\n", "text/event-stream"),
    ]);
    let local = Local {
        http: DynHttpClient::new(mock.clone()),
        home: PathBuf::new(),
        program: Program::Test(None),
        profile: None,
    };
    local
        .send(
            Request::get("https://api.anthropic.com/v1/models")
                .body(Bytes::new())
                .unwrap(),
        )
        .await
        .unwrap();
    local
        .send_streaming(
            Request::post("https://chatgpt.com/backend-api/codex/responses")
                .body(Bytes::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mock.requests().len(), 2);
}

#[tokio::test]
#[ignore = "needs an installed Claude Code client; uses a fake account and a loopback server"]
async fn installed_with_loopback_only() {
    let home = tempfile::tempdir().unwrap();
    let mock = r#"#!/usr/bin/python3
import os, sys, json, subprocess, threading, http.server
from pathlib import Path
mode = Path(__file__).with_name('mode').read_text()
class Fake(http.server.BaseHTTPRequestHandler):
    def log_message(self,*args): pass
    def do_GET(self): self.send_error(404)
    def do_POST(self):
        data = self.rfile.read(int(self.headers.get('content-length',0)))
        if not self.path.startswith('/v1/messages'):
            self.send_error(404)
            return
        body = json.loads(data)
        assert self.headers.get('authorization') == 'Bearer fake-token'
        assert body['model'] == ('claude-sonnet-4-6' if mode == 'sonnet' else 'claude-fable-5-2')
        assert 'private instructions' in str(body['system'])
        names = [t['name'] for t in body.get('tools',[])]
        if mode == 'review': assert 'StructuredOutput' in names
        else:
            assert 'mcp__gratefulagents__shell' in names and 'Bash' not in names
            assert body['output_config']['effort'] == 'high'
        if mode == 'error':
            self.send_response(400)
            self.send_header('content-type','application/json')
            self.end_headers()
            self.wfile.write(b'{"type":"error","error":{"type":"invalid_request_error","message":"model not available"}}')
            return
        self.send_response(200)
        self.send_header('content-type','text/event-stream')
        self.end_headers()
        def emit(kind, **fields):
            row = json.dumps(dict(type=kind,**fields))
            self.wfile.write(('event: '+kind+'\ndata: '+row+'\n\n').encode())
        emit('message_start',message={'id':'msg_test','type':'message','role':'assistant','model':body['model'],'content':[],'usage':{'input_tokens':42,'output_tokens':0},'stop_reason':None,'stop_sequence':None})
        if mode in ('tool','review') and 'tool_result' not in str(body['messages']):
            name = 'StructuredOutput' if mode == 'review' else 'mcp__gratefulagents__shell'
            value = {'decision':'ask','reason':'check'} if mode == 'review' else {'command':'pwd'}
            emit('content_block_start',index=0,content_block={'type':'tool_use','id':'toolu_test','name':name,'input':{}})
            emit('content_block_delta',index=0,delta={'type':'input_json_delta','partial_json':json.dumps(value)})
            reason = 'tool_use'
        else:
            emit('content_block_start',index=0,content_block={'type':'text','text':''})
            emit('content_block_delta',index=0,delta={'type':'text_delta','text':'Hello!'})
            reason = 'end_turn'
        emit('content_block_stop',index=0)
        emit('message_delta',delta={'stop_reason':reason,'stop_sequence':None},usage={'output_tokens':5})
        emit('message_stop')
server = http.server.ThreadingHTTPServer(('127.0.0.1',0),Fake)
threading.Thread(target=server.serve_forever,daemon=True).start()
os.environ['ANTHROPIC_BASE_URL']='http://127.0.0.1:'+str(server.server_port)
os.environ['CLAUDE_CODE_MAX_RETRIES']='0'
fd = int(os.environ['CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR'])
sys.exit(subprocess.call([@CLI@]+sys.argv[1:],pass_fds=(fd,)))
"#;
    let program = script(
        home.path(),
        &mock.replace("@CLI@", &json!(installed().unwrap()).to_string()),
    );
    let mut model = model(home.path(), Some(program));
    let cancel = CancellationToken::new();
    for mode in ["hello", "tool", "review", "error", "sonnet"] {
        if mode == "sonnet" {
            model.model = claude::DEFAULT_MODEL.into();
        }
        std::fs::write(home.path().join("mode"), mode).unwrap();
        let req = if mode == "review" {
            claude::messages::review(
                CompletionRequest::new("hello").preamble("private instructions"),
                json!({"type":"object","properties":{"decision":{"type":"string","enum":["ask","allow","deny"]},"reason":{"type":"string"}},"required":["decision","reason"],"additionalProperties":false}),
            )
        } else {
            request(&model, mode)
        };
        let reply = tokio::time::timeout(Duration::from_secs(25), model.ask(req, &cancel, |_| {}))
            .await
            .expect(mode);
        if mode == "error" {
            let err = reply.err().expect("expected error");
            assert!(err.to_string().contains("unavailable"), "{err}");
        } else {
            let Reply::Whole {
                turn: Event::Assistant { text, calls, .. },
                ..
            } = reply.expect(mode)
            else {
                panic!()
            };
            match mode {
                "tool" => assert_eq!(calls[0].name, "shell"),
                "review" => assert!(text.contains("ask")),
                _ => assert_eq!(text, "Hello!"),
            }
        }
        eprintln!("{mode}: OK");
    }
}
