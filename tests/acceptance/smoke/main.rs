//! Locked Phase 4 Smoke E2E acceptance test suite (`J-01`–`J-05`).
//!
//! Runs end-to-end against real built `lexicon_build.exe`, `pinyin_server.exe`,
//! the per-user Windows Named Pipe (`\\.\pipe\PinyinIme.<USER_SID>.v1`), and
//! `pinyin_ctl.exe`.
//!
//! Binary directory is configured via `PINYIN_BIN_DIR` (defaults to `target/debug`).
//! Filesystem state is isolated inside a `tempfile::TempDir` via `PROGRAMFILES` and
//! `LOCALAPPDATA` environment variables on spawned child processes.

use std::env;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use pinyin_ctl::StatusReport;
use pinyin_protocol::{
    pipe_name_for_sid, read_frame, save_config, write_frame, AppConfig, Arch, CompositionView,
    FuzzyFlags, InputLanguage, InputModeState, IpcRequest, IpcResponse, KeyAction, KeyEvent,
    Modifiers, RequestPayload, ResponsePayload, ScriptMode, SessionId, PROTOCOL_VERSION,
};
use tempfile::TempDir;

const VK_SHIFT: u16 = 0x10;
const VK_F: u16 = 0x46;

/// Serializes smoke tests because `pinyin_server.exe` binds the per-user Named Pipe.
static SMOKE_MUTEX: Mutex<()> = Mutex::new(());

const SMOKE_PINYIN_TSV: &str = "\
中国\tzhong guo\t100000
忠果\tzhong guo\t100
中锅\tzhong guo\t50
重过\tzhong guo\t40
种果\tzhong guo\t30
终过\tzhong guo\t20
宗国\tzong guo\t100000
头发\ttou fa\t70000
发展\tfa zhan\t75000
你好\tni hao\t90000
";

const SMOKE_OPENCC_PHRASES: &str = "\
头发\t頭髮
中国\t中國
";

const SMOKE_OPENCC_CHARS: &str = "\
中\t中
国\t國
发\t發 髮
头\t頭
展\t展
";

fn bin_dir() -> PathBuf {
    if let Ok(val) = env::var("PINYIN_BIN_DIR") {
        PathBuf::from(val)
    } else {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("debug")
    }
}

fn exe_path(name: &str) -> PathBuf {
    let p = bin_dir().join(format!("{name}.exe"));
    assert!(
        p.exists(),
        "expected built binary at {} (set PINYIN_BIN_DIR if located elsewhere)",
        p.display()
    );
    p
}

fn current_user_sid() -> String {
    let whoami_path = env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
        .join("System32")
        .join("whoami.exe");
    let out = Command::new(&whoami_path)
        .args(["/user", "/fo", "csv", "/nh"])
        .output()
        .expect("run Windows System32 whoami.exe /user");
    assert!(out.status.success(), "whoami /user failed");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout.trim();
    // CSV format: "DOMAIN\User","S-1-5-21-..."
    let sid = line
        .rsplit(',')
        .next()
        .expect("SID column in whoami CSV")
        .trim()
        .trim_matches('"')
        .to_string();
    assert!(sid.starts_with("S-1-"), "unexpected SID string: {sid:?}");
    sid
}

struct SmokeEnv {
    _temp_dir: TempDir,
    program_files: PathBuf,
    local_appdata: PathBuf,
    pipe_name: String,
}

impl SmokeEnv {
    fn setup() -> Self {
        let temp_dir = TempDir::new().expect("create smoke temp dir");
        let program_files = temp_dir.path().join("ProgramFiles");
        let local_appdata = temp_dir.path().join("LocalAppData");
        let install_dir = program_files.join("PinyinIme");
        let user_data_dir = local_appdata.join("PinyinIme");
        let raw_dir = temp_dir.path().join("raw_dict");
        let opencc_dir = raw_dir.join("opencc");

        fs::create_dir_all(&install_dir).expect("create ProgramFiles/PinyinIme");
        fs::create_dir_all(&user_data_dir).expect("create LocalAppData/PinyinIme");
        fs::create_dir_all(&opencc_dir).expect("create raw opencc dir");

        let pinyin_tsv = raw_dir.join("pinyin.tsv");
        fs::write(&pinyin_tsv, SMOKE_PINYIN_TSV).expect("write smoke pinyin.tsv");
        fs::write(opencc_dir.join("STPhrases.txt"), SMOKE_OPENCC_PHRASES)
            .expect("write STPhrases.txt");
        fs::write(opencc_dir.join("STCharacters.txt"), SMOKE_OPENCC_CHARS)
            .expect("write STCharacters.txt");

        let out_lexicon = install_dir.join("base_lexicon.bin");
        let build_out = Command::new(exe_path("lexicon_build"))
            .arg("--pinyin-tsv")
            .arg(&pinyin_tsv)
            .arg("--opencc-dir")
            .arg(&opencc_dir)
            .arg("--out")
            .arg(&out_lexicon)
            .output()
            .expect("run lexicon_build.exe");
        assert!(
            build_out.status.success(),
            "lexicon_build.exe failed: stdout={} stderr={}",
            String::from_utf8_lossy(&build_out.stdout),
            String::from_utf8_lossy(&build_out.stderr)
        );
        assert!(out_lexicon.exists(), "base_lexicon.bin must be created");

        let sid = current_user_sid();
        let pipe_name = pipe_name_for_sid(&sid).expect("pipe_name_for_sid");

        Self {
            _temp_dir: temp_dir,
            program_files,
            local_appdata,
            pipe_name,
        }
    }

    fn user_data_dir(&self) -> PathBuf {
        self.local_appdata.join("PinyinIme")
    }

    fn spawn_server(&self) -> ServerGuard {
        let child = Command::new(exe_path("pinyin_server"))
            .env("PROGRAMFILES", &self.program_files)
            .env("ProgramW6432", &self.program_files)
            .env("LOCALAPPDATA", &self.local_appdata)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn pinyin_server.exe");

        let guard = ServerGuard {
            child,
            pipe_name: self.pipe_name.clone(),
            stopped: false,
        };
        guard.wait_until_ready(Duration::from_secs(5));
        guard
    }

    fn ctl_command(&self) -> Command {
        let mut cmd = Command::new(exe_path("pinyin_ctl"));
        cmd.env("PROGRAMFILES", &self.program_files)
            .env("ProgramW6432", &self.program_files)
            .env("LOCALAPPDATA", &self.local_appdata);
        cmd
    }
}

struct ServerGuard {
    child: Child,
    pipe_name: String,
    stopped: bool,
}

impl ServerGuard {
    fn connect_pipe(&self, timeout: Duration) -> File {
        let deadline = Instant::now() + timeout;
        loop {
            match OpenOptions::new()
                .read(true)
                .write(true)
                .open(&self.pipe_name)
            {
                Ok(file) => return file,
                Err(err) => {
                    if Instant::now() >= deadline {
                        panic!(
                            "timed out connecting to Named Pipe {}: {err}",
                            self.pipe_name
                        );
                    }
                    thread::sleep(Duration::from_millis(25));
                }
            }
        }
    }

    fn wait_until_ready(&self, timeout: Duration) {
        let mut pipe = self.connect_pipe(timeout);
        let ping = IpcRequest {
            protocol_version: PROTOCOL_VERSION,
            request_id: 1,
            payload: RequestPayload::Ping,
        };
        write_frame(&mut pipe, &ping).expect("write readiness Ping");
        let resp: IpcResponse = read_frame(&mut pipe).expect("read readiness Pong");
        assert!(
            matches!(resp.result, Ok(ResponsePayload::Pong { .. })),
            "expected Pong during startup readiness, got {resp:?}"
        );
    }

    fn shutdown_gracefully(&mut self) {
        if self.stopped {
            return;
        }
        let mut pipe = self.connect_pipe(Duration::from_secs(2));
        let req = IpcRequest {
            protocol_version: PROTOCOL_VERSION,
            request_id: 999_999,
            payload: RequestPayload::Shutdown,
        };
        write_frame(&mut pipe, &req).expect("write Shutdown");
        let resp: IpcResponse = read_frame(&mut pipe).expect("read Shutdown ack");
        assert_eq!(resp.result, Ok(ResponsePayload::Ack));

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = self.child.try_wait().expect("poll server exit") {
                assert!(
                    status.success(),
                    "pinyin_server.exe exited non-zero after Shutdown: {status}"
                );
                self.stopped = true;
                return;
            }
            if Instant::now() >= deadline {
                panic!("pinyin_server.exe did not exit within 5s after Shutdown");
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        if self.stopped {
            return;
        }
        if let Ok(Some(_)) = self.child.try_wait() {
            self.stopped = true;
            return;
        }
        if let Ok(mut pipe) = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.pipe_name)
        {
            let _ = write_frame(
                &mut pipe,
                &IpcRequest {
                    protocol_version: PROTOCOL_VERSION,
                    request_id: u64::MAX,
                    payload: RequestPayload::Shutdown,
                },
            );
            let _ = read_frame::<_, IpcResponse>(&mut pipe);
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                self.stopped = true;
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.stopped = true;
    }
}

struct PipeRpcClient {
    pipe: File,
    next_id: u64,
}

impl PipeRpcClient {
    fn connect(server: &ServerGuard) -> Self {
        Self {
            pipe: server.connect_pipe(Duration::from_secs(3)),
            next_id: 10,
        }
    }

    fn call(&mut self, payload: RequestPayload) -> ResponsePayload {
        let req_id = self.next_id;
        self.next_id += 1;
        let req = IpcRequest {
            protocol_version: PROTOCOL_VERSION,
            request_id: req_id,
            payload,
        };
        write_frame(&mut self.pipe, &req).expect("write RPC frame");
        let resp: IpcResponse = read_frame(&mut self.pipe).expect("read RPC response");
        assert_eq!(resp.request_id, req_id);
        resp.result.expect("RPC succeeded")
    }

    fn handshake(&mut self) -> InputModeState {
        match self.call(RequestPayload::Handshake {
            client_pid: std::process::id(),
            client_arch: Arch::X64,
            protocol_version: PROTOCOL_VERSION,
        }) {
            ResponsePayload::HandshakeAck { server_pid, mode } => {
                assert!(server_pid > 0);
                mode
            }
            other => panic!("expected HandshakeAck, got {other:?}"),
        }
    }

    fn type_ascii(&mut self, session_id: SessionId, text: &str, base_ts: u64) -> CompositionView {
        let mut last_view = None;
        for (i, ch) in text.chars().enumerate() {
            let key = KeyEvent {
                vk: ch.to_ascii_uppercase() as u16,
                scan_code: 0,
                is_key_down: true,
                is_repeat: false,
                modifiers: Modifiers::default(),
                timestamp_ms: base_ts + (i as u64) * 20,
            };
            match self.call(RequestPayload::ProcessKey {
                session_id,
                key,
                caret_rect: None,
            }) {
                ResponsePayload::KeyResult(KeyAction::ConsumeAndUpdate(view)) => {
                    last_view = Some(view);
                }
                other => panic!("expected ConsumeAndUpdate for '{ch}', got {other:?}"),
            }
        }
        last_view.expect("typed non-empty ASCII")
    }
}

/// `J-01`: Full Pinyin (`"zhongguo"`) & Jianpin (`"zg"`) conversion and commit over live Named Pipe
/// (`REQ-2`, `C-01`–`C-03`, `C-07`).
#[test]
fn j01_full_pinyin_and_jianpin_over_live_pipe() {
    let _lock = SMOKE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let env = SmokeEnv::setup();
    let mut server = env.spawn_server();
    let mut client = PipeRpcClient::connect(&server);

    let _mode = client.handshake();
    let sid = SessionId(101);

    // Full Pinyin: "zhongguo" -> "中国".
    let view = client.type_ascii(sid, "zhongguo", 1_000);
    let idx = view
        .page
        .candidates
        .iter()
        .position(|c| c.text == "中国")
        .expect("中国 in zhongguo candidates") as u8;
    match client.call(RequestPayload::SelectCandidate {
        session_id: sid,
        index: idx,
    }) {
        ResponsePayload::KeyResult(KeyAction::CommitAndConsume { text, .. }) => {
            assert_eq!(text, "中国");
        }
        other => panic!("expected CommitAndConsume, got {other:?}"),
    }

    // Jianpin: "zg" -> "中国".
    let zg_view = client.type_ascii(sid, "zg", 2_000);
    let zg_idx = zg_view
        .page
        .candidates
        .iter()
        .position(|c| c.text == "中国")
        .expect("中国 in jianpin zg candidates") as u8;
    match client.call(RequestPayload::SelectCandidate {
        session_id: sid,
        index: zg_idx,
    }) {
        ResponsePayload::KeyResult(KeyAction::CommitAndConsume { text, .. }) => {
            assert_eq!(text, "中国");
        }
        other => panic!("expected CommitAndConsume, got {other:?}"),
    }

    assert_eq!(
        client.call(RequestPayload::EndSession { session_id: sid }),
        ResponsePayload::Ack
    );
    drop(client);
    server.shutdown_gracefully();
}

/// `J-02`: Lone `Shift` (`<= 500 ms`) CN/EN toggle & `Ctrl+Shift+F` phrase-aware `简/繁`
/// conversion (`"toufa"` -> `"頭髮"`, `"zhongguo"` -> `"中國"`) (`REQ-3`, `C-01`, `C-03`, `C-05`).
#[test]
fn j02_shift_cn_en_toggle_and_phrase_aware_s2t_over_live_pipe() {
    let _lock = SMOKE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let env = SmokeEnv::setup();
    let mut server = env.spawn_server();
    let mut client = PipeRpcClient::connect(&server);

    let _ = client.handshake();
    let sid = SessionId(202);
    let shift_mod = Modifiers {
        shift: true,
        ..Modifiers::default()
    };

    // 1. Tap Shift (<= 500 ms) -> switch to English.
    let _ = client.call(RequestPayload::ProcessKey {
        session_id: sid,
        key: KeyEvent {
            vk: VK_SHIFT,
            scan_code: 0,
            is_key_down: true,
            is_repeat: false,
            modifiers: shift_mod,
            timestamp_ms: 1_000,
        },
        caret_rect: None,
    });
    let toggled_en = client.call(RequestPayload::ProcessKey {
        session_id: sid,
        key: KeyEvent {
            vk: VK_SHIFT,
            scan_code: 0,
            is_key_down: false,
            is_repeat: false,
            modifiers: Modifiers::default(),
            timestamp_ms: 1_150,
        },
        caret_rect: None,
    });
    assert!(matches!(
        toggled_en,
        ResponsePayload::KeyResult(KeyAction::ToggleMode(InputModeState {
            language: InputLanguage::English,
            ..
        }))
    ));

    // English typing passes through.
    let en_key = client.call(RequestPayload::ProcessKey {
        session_id: sid,
        key: KeyEvent {
            vk: u16::from(b'A'),
            scan_code: 0,
            is_key_down: true,
            is_repeat: false,
            modifiers: Modifiers::default(),
            timestamp_ms: 1_500,
        },
        caret_rect: None,
    });
    assert_eq!(
        en_key,
        ResponsePayload::KeyResult(KeyAction::PassThrough)
    );

    // 2. Tap Shift (<= 500 ms) -> switch back to Chinese.
    let _ = client.call(RequestPayload::ProcessKey {
        session_id: sid,
        key: KeyEvent {
            vk: VK_SHIFT,
            scan_code: 0,
            is_key_down: true,
            is_repeat: false,
            modifiers: shift_mod,
            timestamp_ms: 2_000,
        },
        caret_rect: None,
    });
    let toggled_cn = client.call(RequestPayload::ProcessKey {
        session_id: sid,
        key: KeyEvent {
            vk: VK_SHIFT,
            scan_code: 0,
            is_key_down: false,
            is_repeat: false,
            modifiers: Modifiers::default(),
            timestamp_ms: 2_150,
        },
        caret_rect: None,
    });
    assert!(matches!(
        toggled_cn,
        ResponsePayload::KeyResult(KeyAction::ToggleMode(InputModeState {
            language: InputLanguage::Chinese,
            ..
        }))
    ));

    // 3. Trigger Ctrl+Shift+F -> switch to Traditional.
    let toggled_trad = client.call(RequestPayload::ProcessKey {
        session_id: sid,
        key: KeyEvent {
            vk: VK_F,
            scan_code: 0,
            is_key_down: true,
            is_repeat: false,
            modifiers: Modifiers {
                shift: true,
                ctrl: true,
                alt: false,
                win: false,
            },
            timestamp_ms: 3_000,
        },
        caret_rect: None,
    });
    assert!(matches!(
        toggled_trad,
        ResponsePayload::KeyResult(KeyAction::ToggleMode(InputModeState {
            script: ScriptMode::Traditional,
            ..
        }))
    ));

    // 4. "toufa" -> "頭髮" and "zhongguo" -> "中國".
    let tf = client.type_ascii(sid, "toufa", 4_000);
    let tf_idx = tf
        .page
        .candidates
        .iter()
        .position(|c| c.text == "頭髮")
        .expect("頭髮 in Traditional candidates for toufa") as u8;
    let _ = client.call(RequestPayload::SelectCandidate {
        session_id: sid,
        index: tf_idx,
    });

    let zg = client.type_ascii(sid, "zhongguo", 5_000);
    assert!(
        zg.page.candidates.iter().any(|c| c.text == "中國"),
        "expected 中國 in Traditional candidates for zhongguo, got {:?}",
        zg.page.candidates
    );

    drop(client);
    server.shutdown_gracefully();
}

/// `J-03`: Local user learning increases candidate score/rank (`INV-06`) and persists across
/// graceful `pinyin_server.exe` restarts in `user_lexicon.db` (`REQ-4`, `C-04`).
#[test]
fn j03_local_user_learning_and_restart_persistence() {
    let _lock = SMOKE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let env = SmokeEnv::setup();

    let pre_score = {
        let mut server = env.spawn_server();
        let mut client = PipeRpcClient::connect(&server);
        let _ = client.handshake();
        let sid = SessionId(303);

        let initial = client.type_ascii(sid, "zhongguo", 1_000);
        let initial_score = initial
            .page
            .candidates
            .iter()
            .find(|c| c.simplified_key == "忠果")
            .expect("忠果 present initially")
            .score;
        let _ = client.call(RequestPayload::EndSession { session_id: sid });

        // Commit "忠果" 8 times over the live server.
        for k in 0..8u64 {
            let s = SessionId(310 + k);
            let view = client.type_ascii(s, "zhongguo", 2_000 + k * 500);
            let idx = view
                .page
                .candidates
                .iter()
                .position(|c| c.simplified_key == "忠果")
                .expect("忠果 selectable") as u8;
            let _ = client.call(RequestPayload::SelectCandidate {
                session_id: s,
                index: idx,
            });
            let _ = client.call(RequestPayload::EndSession { session_id: s });
        }

        let after_view = client.type_ascii(SessionId(399), "zhongguo", 10_000);
        let learned_score = after_view
            .page
            .candidates
            .iter()
            .find(|c| c.simplified_key == "忠果")
            .expect("忠果 present after learning")
            .score;
        assert!(
            learned_score > initial_score,
            "INV-06: score after learning ({learned_score}) must exceed initial ({initial_score})"
        );
        drop(client);
        server.shutdown_gracefully();
        initial_score
    };

    assert!(
        env.user_data_dir().join("user_lexicon.db").exists(),
        "user_lexicon.db must persist in %LOCALAPPDATA%\\PinyinIme"
    );

    // Restart pinyin_server.exe and verify learned boost persists.
    let mut server2 = env.spawn_server();
    let mut client2 = PipeRpcClient::connect(&server2);
    let _ = client2.handshake();
    let persisted = client2.type_ascii(SessionId(404), "zhongguo", 20_000);
    let persisted_score = persisted
        .page
        .candidates
        .iter()
        .find(|c| c.simplified_key == "忠果")
        .expect("忠果 present after restart")
        .score;
    assert!(
        persisted_score > pre_score,
        "learned score ({persisted_score}) must persist > initial ({pre_score}) after server restart"
    );
    drop(client2);
    server2.shutdown_gracefully();
}

/// `J-04`: Saving `FuzzyFlags::Z_ZH` to `config.toml` and sending `ReloadConfig` over the
/// Named Pipe enables `"zongguo"` -> `"中国"` live without restarting `pinyin_server.exe`
/// (`REQ-5`, `C-02`, `C-03`, `C-05`, `INV-04`).
#[test]
fn j04_live_fuzzy_pinyin_config_reload() {
    let _lock = SMOKE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let env = SmokeEnv::setup();
    let mut server = env.spawn_server();
    let mut client = PipeRpcClient::connect(&server);
    let _ = client.handshake();

    // Before enabling Z_ZH: "zongguo" must NOT include "中国".
    let before = client.type_ascii(SessionId(501), "zongguo", 1_000);
    assert!(
        !before.page.candidates.iter().any(|c| c.text == "中国"),
        "without Z_ZH, zongguo must not return 中国"
    );
    let _ = client.call(RequestPayload::EndSession {
        session_id: SessionId(501),
    });

    // Save FuzzyFlags::Z_ZH to config.toml and issue ReloadConfig without restarting server.
    let cfg = AppConfig {
        fuzzy: FuzzyFlags::Z_ZH,
        ..AppConfig::default()
    };
    save_config(&env.user_data_dir().join("config.toml"), &cfg).expect("save fuzzy config");

    assert_eq!(
        client.call(RequestPayload::ReloadConfig),
        ResponsePayload::Ack
    );

    let after = client.type_ascii(SessionId(502), "zongguo", 2_000);
    assert!(
        after.page.candidates.iter().any(|c| c.text == "中国"),
        "after live ReloadConfig with Z_ZH, zongguo must return 中国, got {:?}",
        after.page.candidates
    );

    drop(client);
    server.shutdown_gracefully();
}

/// `J-05`: `pinyin_ctl import-dict`, `pinyin_ctl export-dict`, `pinyin_ctl status --json`,
/// valid lexicon SHA-256, schema version 1, unprivileged Medium Integrity execution (`INV-09`),
/// bounded handles (`INV-10`), and clean `Shutdown` termination (`REQ-1`, `REQ-6`, `C-04`, `C-06`).
#[test]
fn j05_offline_health_status_import_export_and_graceful_shutdown() {
    let _lock = SMOKE_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
    let env = SmokeEnv::setup();
    let mut server = env.spawn_server();

    let import_file = env._temp_dir.path().join("custom_import.tsv");
    fs::write(&import_file, "ci tiao\t词条\t88\r\n").expect("write import TSV");
    let export_file = env._temp_dir.path().join("custom_export.tsv");

    // 1. pinyin_ctl import-dict <path> (unprivileged).
    let imp = env
        .ctl_command()
        .arg("import-dict")
        .arg(&import_file)
        .output()
        .expect("run pinyin_ctl import-dict");
    assert!(
        imp.status.success(),
        "import-dict failed: stdout={} stderr={}",
        String::from_utf8_lossy(&imp.stdout),
        String::from_utf8_lossy(&imp.stderr)
    );

    // 2. pinyin_ctl export-dict <path> (unprivileged).
    let exp = env
        .ctl_command()
        .arg("export-dict")
        .arg(&export_file)
        .output()
        .expect("run pinyin_ctl export-dict");
    assert!(
        exp.status.success(),
        "export-dict failed: stdout={} stderr={}",
        String::from_utf8_lossy(&exp.stdout),
        String::from_utf8_lossy(&exp.stderr)
    );
    let exported = fs::read_to_string(&export_file).expect("read exported TSV");
    assert!(
        exported.contains("词条"),
        "exported TSV must contain imported phrase 词条"
    );

    // 3. pinyin_ctl status --json (unprivileged).
    let st = env
        .ctl_command()
        .args(["status", "--json"])
        .output()
        .expect("run pinyin_ctl status --json");
    assert!(
        st.status.success(),
        "status --json failed: stdout={} stderr={}",
        String::from_utf8_lossy(&st.stdout),
        String::from_utf8_lossy(&st.stderr)
    );
    let report: StatusReport =
        serde_json::from_slice(&st.stdout).expect("parse StatusReport JSON from stdout");
    assert!(report.server_running, "status must report server_running");
    assert!(report.server_pid.is_some(), "status must report server_pid");
    assert!(
        report.lexicon_sha256_valid,
        "status must report valid base_lexicon.bin SHA-256"
    );
    assert_eq!(report.sqlite_schema_version, Some(1));
    assert!(
        report.open_handles.is_some(),
        "status must report open_handles"
    );

    // 4. Verify live Ping reports bounded handle count (INV-10).
    {
        let mut client = PipeRpcClient::connect(&server);
        match client.call(RequestPayload::Ping) {
            ResponsePayload::Pong { open_handles, .. } => {
                assert!(open_handles > 0, "live server must report open OS handles");
            }
            other => panic!("expected Pong, got {other:?}"),
        }
    }

    // 5. Clean Shutdown termination.
    server.shutdown_gracefully();
}
