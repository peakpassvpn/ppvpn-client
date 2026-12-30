//! Integration tests for `ppvpn bootstrap` commands (`status`, `apply`,
//! `clear`, `keygen`, `sign`) and startup loading of `bootstrap-override.json`.

use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};

use ppvpn_account::bootstrap_code::{decode_ed25519_key_32, BootstrapTrustConfig};
use ppvpn_cli::buildinfo::{BuildConfig, Profile};
use ppvpn_cli::env::{Env, Os};
use ppvpn_cli::keystore::MemoryStore;
use ppvpn_cli::paths::Paths;
use ppvpn_cli::Hooks;
use serde_json::Value;

struct CliHarness {
    home: tempfile::TempDir,
    hooks: Hooks,
}

struct Outcome {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Outcome {
    fn json(&self) -> Value {
        assert_eq!(
            self.stdout.lines().count(),
            1,
            "--json must emit one line: {:?}",
            self.stdout
        );
        serde_json::from_str(&self.stdout).expect("valid JSON output")
    }
}

impl CliHarness {
    fn new(default_base: &str, trust: Option<BootstrapTrustConfig>) -> Self {
        let store = Arc::new(MemoryStore::default());
        Self {
            home: tempfile::tempdir().unwrap(),
            hooks: Hooks {
                build: Some(BuildConfig {
                    profile: Profile::Prod,
                    api_base: default_base.to_string(),
                }),
                store: Some(store),
                bootstrap_trust: trust,
                api_hook: None,
            },
        }
    }

    fn env(&self) -> Env {
        let home = self.home.path().to_str().unwrap();
        let config = format!("{home}/config");
        let state = format!("{home}/state");
        Env::with_vars(
            Os::current(),
            &[
                ("HOME", home),
                ("XDG_CONFIG_HOME", &config),
                ("XDG_STATE_HOME", &state),
            ],
        )
    }

    fn paths(&self) -> Paths {
        Paths::resolve(&self.env()).unwrap()
    }

    fn run(&self, args: &[&str]) -> Outcome {
        let argv: Vec<std::ffi::OsString> = std::iter::once("ppvpn")
            .chain(args.iter().copied())
            .map(Into::into)
            .collect();
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        let code = ppvpn_cli::run_with(&argv, &self.env(), &self.hooks, &mut stdout, &mut stderr);
        Outcome {
            code,
            stdout: String::from_utf8(stdout).unwrap(),
            stderr: String::from_utf8(stderr).unwrap(),
        }
    }
}

#[test]
fn unconfigured_build_fails_closed_on_bootstrap_apply() {
    let cli = CliHarness::new(
        "https://default.example.test",
        Some(BootstrapTrustConfig::with_keys(Vec::new(), 0)),
    );
    let status = cli.run(&["--json", "bootstrap", "status"]);
    assert_eq!(status.code, 0, "{}", status.stderr);
    let status_json = status.json();
    assert_eq!(status_json["ok"], true);
    assert_eq!(status_json["key_configured"], false);
    assert_eq!(status_json["active"], false);
    assert_eq!(status_json["api_base"], "https://default.example.test");

    // Generate a syntactically valid signed code with an external key:
    // without a configured trust key, apply must still fail closed.
    let key_file = cli.home.path().join("operator.key");
    let keygen = cli.run(&[
        "--json",
        "bootstrap",
        "keygen",
        "--out",
        key_file.to_str().unwrap(),
    ]);
    assert_eq!(keygen.code, 0, "{}", keygen.stderr);

    let signed = cli.run(&[
        "--json",
        "bootstrap",
        "sign",
        "--key",
        key_file.to_str().unwrap(),
        "--api-base",
        "https://recovery.example.test",
        "--revision",
        "1",
        "--ttl",
        "24h",
    ]);
    assert_eq!(signed.code, 0, "{}", signed.stderr);
    let code_uri = signed.json()["code"].as_str().unwrap().to_string();

    let applied = cli.run(&["--json", "bootstrap", "apply", &code_uri]);
    assert_eq!(applied.code, 6, "{}", applied.stdout);
    assert_eq!(applied.json()["code"], "BOOTSTRAP_KEY_NOT_CONFIGURED");
}

#[test]
fn keygen_sign_apply_startup_reload_rollback_rejection_and_clear_lifecycle() {
    let temp = tempfile::tempdir().unwrap();
    let key_primary = temp.path().join("keys/primary.seed");
    let key_next = temp.path().join("keys/next.seed");

    let unconfigured = CliHarness::new("https://default.example.test", None);
    let gen1 = unconfigured.run(&[
        "--json",
        "bootstrap",
        "keygen",
        "--out",
        key_primary.to_str().unwrap(),
    ]);
    assert_eq!(gen1.code, 0, "{}", gen1.stderr);
    let gen1_json = gen1.json();
    let pub1_hex = gen1_json["public_key_hex"].as_str().unwrap().to_string();
    assert_eq!(pub1_hex.len(), 64);

    // Key file is 0600 and its private seed was never printed to stdout/stderr.
    let seed_on_disk = std::fs::read_to_string(&key_primary).unwrap();
    assert_eq!(
        std::fs::metadata(&key_primary)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(!gen1.stdout.contains(seed_on_disk.trim()));
    assert!(!gen1.stderr.contains(seed_on_disk.trim()));

    // Refuses to overwrite an existing signing key file.
    let dup = unconfigured.run(&[
        "--json",
        "bootstrap",
        "keygen",
        "--out",
        key_primary.to_str().unwrap(),
    ]);
    assert_eq!(dup.code, 8);
    assert_eq!(dup.json()["code"], "KEY_FILE_EXISTS");

    // Second rotation slot key.
    let gen2 = unconfigured.run(&[
        "--json",
        "bootstrap",
        "keygen",
        "--out",
        key_next.to_str().unwrap(),
    ]);
    assert_eq!(gen2.code, 0);
    let pub2_b64 = gen2.json()["public_key_base64url"]
        .as_str()
        .unwrap()
        .to_string();

    let trust = BootstrapTrustConfig::with_keys(
        vec![
            decode_ed25519_key_32(&pub1_hex).unwrap(),
            decode_ed25519_key_32(&pub2_b64).unwrap(),
        ],
        2,
    );
    #[derive(Debug, PartialEq, Eq)]
    struct ObservedApi {
        default_base: String,
        telemetry_base: Option<String>,
        has_override: bool,
    }
    let mut cli = CliHarness::new("https://default.example.test", Some(trust));
    let observed_api: Arc<Mutex<Vec<ObservedApi>>> = Arc::new(Mutex::new(Vec::new()));
    let observed_clone = observed_api.clone();
    cli.hooks.api_hook = Some(Arc::new(move |api| {
        // api_hook runs right before apply_origin_override; verify default_base here.
        observed_clone.lock().unwrap().push(ObservedApi {
            default_base: api.default_base().to_string(),
            telemetry_base: api.dedicated_telemetry_base(),
            has_override: api.has_origin_override(),
        });
    }));

    // Revision 1 is below min_revision (2) -> rejected.
    let rev1 = cli
        .run(&[
            "bootstrap",
            "sign",
            "--key",
            key_primary.to_str().unwrap(),
            "--api-base",
            "https://recovery-r1.example.test",
            "--revision",
            "1",
        ])
        .stdout;
    let low = cli.run(&["--json", "bootstrap", "apply", rev1.trim()]);
    assert_eq!(low.code, 2);
    assert_eq!(low.json()["code"], "BOOTSTRAP_REVISION_BELOW_MINIMUM");

    // Sign revision 2 with primary key and dedicated telemetry origin.
    let rev2_uri = cli
        .run(&[
            "bootstrap",
            "sign",
            "--key",
            key_primary.to_str().unwrap(),
            "--api-base",
            "https://recovery-r2.example.test",
            "--telemetry-base",
            "https://telemetry-r2.example.test",
            "--revision",
            "2",
            "--ttl",
            "7d",
        ])
        .stdout;
    let wrapped_prose = format!(
        "Support connection code:\n  {}  \nPaste this in your client.",
        rev2_uri.trim()
    );
    let apply_r2 = cli.run(&["--json", "bootstrap", "apply", &wrapped_prose]);
    assert_eq!(apply_r2.code, 0, "{}", apply_r2.stdout);
    let apply_r2_json = apply_r2.json();
    assert_eq!(apply_r2_json["active"], true);
    assert_eq!(apply_r2_json["revision"], 2);
    assert_eq!(
        apply_r2_json["api_base"],
        "https://recovery-r2.example.test"
    );
    assert_eq!(
        apply_r2_json["telemetry_base"],
        "https://telemetry-r2.example.test"
    );

    // Persisted file in state_dir has 0600 permissions.
    let override_path = cli.paths().state_dir.join("bootstrap-override.json");
    assert!(override_path.exists());
    assert_eq!(
        std::fs::metadata(&override_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // Replay of revision 2 is rejected.
    let replay = cli.run(&["--json", "bootstrap", "apply", rev2_uri.trim()]);
    assert_eq!(replay.code, 2);
    assert_eq!(replay.json()["code"], "BOOTSTRAP_REVISION_ROLLBACK");

    // Doctor reflects the active bootstrap override on startup.
    let doc = cli.run(&["--json", "doctor"]);
    assert_eq!(doc.code, 0);
    let doc_json = doc.json();
    assert_eq!(doc_json["api_origin"], "https://recovery-r2.example.test");
    assert_eq!(doc_json["bootstrap_override"]["active"], true);
    assert_eq!(doc_json["bootstrap_override"]["revision"], 2);
    assert_eq!(
        doc_json["bootstrap_override"]["default_api_origin"],
        "https://default.example.test"
    );

    // Sign revision 3 using the NEXT key slot -> seamlessly rotates upward.
    let rev3_uri = cli
        .run(&[
            "bootstrap",
            "sign",
            "--key",
            key_next.to_str().unwrap(),
            "--api-base",
            "https://recovery-r3.example.test",
            "--revision",
            "3",
            "--ttl",
            "48h",
        ])
        .stdout;
    let apply_r3 = cli.run(&["--json", "bootstrap", "apply", rev3_uri.trim()]);
    assert_eq!(apply_r3.code, 0, "{}", apply_r3.stdout);
    assert_eq!(apply_r3.json()["revision"], 3);
    assert_eq!(
        apply_r3.json()["api_base"],
        "https://recovery-r3.example.test"
    );

    // verify `auth_with_bootstrap` configures `Api` with the persisted override.
    let resolved = ppvpn_cli::bootstrap::resolve_effective_config(&cli.env(), &cli.hooks).unwrap();
    assert_eq!(
        resolved.effective_config.api_base,
        "https://recovery-r3.example.test"
    );
    let auth = ppvpn_cli::account::auth_with_bootstrap(
        &resolved.default_config,
        resolved.active_override.as_ref(),
        cli.hooks.api_hook.as_deref(),
        &cli.env(),
        Arc::new(MemoryStore::default()),
    );
    assert_eq!(auth.api().base(), "https://recovery-r3.example.test");
    assert_eq!(auth.api().default_base(), "https://default.example.test");
    assert!(auth.api().has_origin_override());
    assert_eq!(
        auth.api().telemetry_base(),
        "https://recovery-r3.example.test"
    );
    assert_eq!(
        observed_api.lock().unwrap().as_slice(),
        &[ObservedApi {
            default_base: "https://default.example.test".into(),
            telemetry_base: None,
            has_override: false,
        }]
    );

    // Advancing compiled min_revision past 3 automatically retires and deletes
    // the stale override file on the next startup.
    cli.hooks.bootstrap_trust = Some(BootstrapTrustConfig::with_keys(
        vec![decode_ed25519_key_32(&pub2_b64).unwrap()],
        5,
    ));
    let retired_status = cli.run(&["--json", "bootstrap", "status"]);
    assert_eq!(retired_status.code, 0);
    assert_eq!(retired_status.json()["active"], false);
    assert_eq!(
        retired_status.json()["api_base"],
        "https://default.example.test"
    );
    assert!(!override_path.exists());

    // Apply revision 5, then clear explicitly.
    let rev5_uri = cli
        .run(&[
            "bootstrap",
            "sign",
            "--key",
            key_next.to_str().unwrap(),
            "--api-base",
            "https://recovery-r5.example.test",
            "--revision",
            "5",
        ])
        .stdout;
    assert_eq!(
        cli.run(&["--json", "bootstrap", "apply", rev5_uri.trim()])
            .code,
        0
    );
    assert!(override_path.exists());

    let cleared = cli.run(&["--json", "bootstrap", "clear"]);
    assert_eq!(cleared.code, 0);
    assert_eq!(cleared.json()["cleared"], true);
    assert_eq!(cleared.json()["active"], false);
    assert_eq!(cleared.json()["api_base"], "https://default.example.test");
    assert!(!override_path.exists());
}
