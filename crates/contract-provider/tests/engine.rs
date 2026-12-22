//! Contracts between the runtime and Terraform core, checked by a real engine.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway config directory with the fixture provider installed.
struct Workspace(PathBuf);

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Workspace {
    fn new() -> Self {
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("tofu-contract-{}-{seq}", std::process::id()));
        let plugins = dir.join("plugins");
        fs::create_dir_all(&plugins).unwrap();
        symlink(
            env!("CARGO_BIN_EXE_contract-provider"),
            plugins.join("terraform-provider-contract"),
        )
        .unwrap();
        fs::write(
            dir.join("tofurc"),
            format!(
                "provider_installation {{\n dev_overrides {{ \"example/contract\" = {plugins:?} }}\n direct {{}}\n}}\n"
            ),
        )
        .unwrap();
        Workspace(dir)
    }

    /// Run the engine on `body`, returning its exit code and combined output.
    fn run(&self, body: &str, args: &[&str]) -> (i32, String) {
        let header = "terraform {\n required_providers {\n  contract = { source = \"example/contract\" }\n }\n}\n";
        fs::write(self.0.join("main.tf"), format!("{header}{body}")).unwrap();
        let engine = if Command::new("tofu").arg("version").output().is_ok() {
            "tofu"
        } else {
            "terraform"
        };
        let out = Command::new(engine)
            .args(args)
            .arg("-no-color")
            .current_dir(&self.0)
            .env("TF_CLI_CONFIG_FILE", self.0.join("tofurc"))
            .output()
            .expect("these tests require `tofu` or `terraform` on PATH (`nix develop`)");
        let text = [out.stdout, out.stderr].concat();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&text).into_owned(),
        )
    }

    #[track_caller]
    fn apply(&self, body: &str) -> String {
        let (code, out) = self.run(body, &["apply", "-auto-approve"]);
        assert_eq!(code, 0, "apply failed:\n{out}");
        out
    }

    #[track_caller]
    fn apply_fails(&self, body: &str, with: &str) {
        let (code, out) = self.run(body, &["apply", "-auto-approve"]);
        assert_ne!(code, 0, "apply should fail:\n{out}");
        assert!(out.contains(with), "expected {with:?} in:\n{out}");
    }

    /// Assert that applying `body` again would change nothing.
    #[track_caller]
    fn converged(&self, body: &str) {
        let (code, out) = self.run(body, &["plan", "-detailed-exitcode"]);
        assert_eq!(code, 0, "plan is not empty:\n{out}");
    }

    fn state(&self) -> String {
        fs::read_to_string(self.0.join("terraform.tfstate")).unwrap()
    }
}

#[test]
fn a_null_computed_attribute_converges() {
    let w = Workspace::new();
    let cfg = "resource \"contract_nullable\" \"a\" {\n name = \"a\"\n}\n";
    w.apply(cfg);
    w.converged(cfg);
}

fn machine(attrs: &str, disk: &str) -> String {
    format!(
        "resource \"contract_machine\" \"a\" {{\n{attrs}\n disk {{\n  {disk}\n }}\n}}\n\
         output \"is\" {{\n value = \"${{contract_machine.a.region}}/${{contract_machine.a.size}}/${{contract_machine.a.generation}}\"\n}}\n"
    )
}

#[test]
fn defaults_apply_whenever_config_is_unset() {
    let w = Workspace::new();
    let ssd = "kind = \"ssd\"";
    let unset = machine("name = \"a\"", ssd);
    assert!(w.apply(&unset).contains("eu/auto/"));
    w.converged(&unset);
    assert!(w
        .apply(&machine("name = \"a\"\nregion = \"us\"", ssd))
        .contains("us/auto/"));
    // Dropping the line goes back to the default, not to the last value.
    assert!(w.apply(&unset).contains("eu/auto/"));
}

#[test]
fn replacement_keeps_configured_optional_computed_values() {
    let w = Workspace::new();
    let ssd = "kind = \"ssd\"";
    w.apply(&machine("name = \"a\"\nsize = \"big\"", ssd));
    let renamed = machine("name = \"b\"\nsize = \"big\"", ssd);
    assert!(w.apply(&renamed).contains("eu/big/created as b"));
    w.converged(&renamed);
}

#[test]
fn force_new_inside_a_block_replaces() {
    let w = Workspace::new();
    w.apply(&machine("name = \"a\"", "kind = \"ssd\""));
    let relabel = w.apply(&machine("name = \"a\"", "kind = \"ssd\"\n  label = \"x\""));
    assert!(
        relabel.contains("0 added, 1 changed, 0 destroyed"),
        "{relabel}"
    );
    let swap = w.apply(&machine("name = \"a\"", "kind = \"hdd\"\n  label = \"x\""));
    assert!(swap.contains("1 added, 0 changed, 1 destroyed"), "{swap}");
}

#[test]
fn an_integer_that_does_not_fit_fails_validation() {
    let w = Workspace::new();
    let (code, out) = w.run(
        &machine("name = \"a\"\nport = 70000", "kind = \"ssd\""),
        &["validate"],
    );
    assert_ne!(code, 0);
    assert!(out.contains("number does not fit in `u16`"), "{out}");
}

#[test]
fn a_forgotten_computed_value_is_an_error_not_an_empty_string() {
    let w = Workspace::new();
    w.apply_fails(
        "resource \"contract_forgetful\" \"a\" {\n name = \"a\"\n}\n",
        "the provider did not set `arn`",
    );
    assert!(w.state().contains("contract_forgetful"), "still tracked");
}

const UNKNOWN: &str = "resource \"terraform_data\" \"t\" {\n input = \"Hello\"\n}\n";

#[test]
fn a_quotient_attribute_can_become_unknown() {
    let w = Workspace::new();
    w.apply("resource \"contract_quotient\" \"a\" {\n name = \"a\"\n}\n");
    let cfg = format!(
        "{UNKNOWN}resource \"contract_quotient\" \"a\" {{\n name = \"a\"\n alias = terraform_data.t.output\n}}\n"
    );
    let (code, out) = w.run(&cfg, &["plan", "-detailed-exitcode"]);
    assert_eq!(code, 2, "{out}");
    assert!(out.contains("alias = (known after apply)"), "{out}");
    // The handler only ever sees `hello`; state keeps what the user wrote.
    w.apply(&cfg);
    assert!(w.state().contains("\"alias\": \"Hello\""), "{}", w.state());
    w.converged(&cfg);
}

#[test]
fn validation_waits_for_unknown_values_and_runs_unconfigured() {
    let w = Workspace::new();
    w.apply(&format!(
        "{UNKNOWN}resource \"contract_validated\" \"a\" {{\n name = terraform_data.t.output\n}}\n"
    ));
    // `validate` never configures the provider; the check must still run.
    let (code, out) = w.run(
        "resource \"contract_validated\" \"a\" {\n name = \"\"\n}\n",
        &["validate"],
    );
    assert_ne!(code, 0);
    assert!(out.contains("name must not be empty"), "{out}");
}

fn flaky(mode: &str) -> String {
    format!(
        "resource \"contract_flaky\" \"a\" {{\n mode = \"{mode}\"\n timeouts {{\n  create = \"1s\"\n }}\n}}\n"
    )
}

#[test]
fn a_half_created_object_is_tracked_however_create_fails() {
    for (mode, error) in [
        ("error", "tagging failed"),
        ("panic", "tagging panicked"),
        ("hang", "create timed out"),
    ] {
        let w = Workspace::new();
        w.apply_fails(&flaky(mode), error);
        let state = w.state();
        assert!(
            state.contains("i-123"),
            "{mode} orphaned the object:\n{state}"
        );
        assert!(state.contains("tainted"), "{mode}: {state}");
    }
}

#[test]
fn private_state_survives_updates_and_failures() {
    let w = Workspace::new();
    // base64("etag-1")
    let kept = |w: &Workspace| w.state().contains("ZXRhZy0x");
    w.apply(&flaky("ok"));
    assert!(kept(&w));
    // `update` itself fails if it does not receive the private state.
    w.apply(&flaky("still ok"));
    assert!(kept(&w), "lost by a successful update");
    w.apply_fails(&flaky("error"), "update failed");
    assert!(kept(&w), "lost by a failed update");
    w.apply(&flaky("ok"));
}

#[test]
fn state_from_before_a_default_existed_still_works() {
    let w = Workspace::new();
    let cfg = "resource \"contract_evolved\" \"a\" {\n name = \"a\"\n}\n";
    let age = || {
        w.apply(cfg);
        let old = w.state().replace("\"region\": \"eu\"", "\"region\": null");
        assert!(old.contains("\"region\": null"));
        fs::write(w.0.join("terraform.tfstate"), old).unwrap();
    };
    age();
    // The remote object never got the default, so introducing it is a change.
    let (code, out) = w.run(cfg, &["plan", "-detailed-exitcode"]);
    assert_eq!(code, 2, "{out}");
    assert!(out.contains("+ region = \"eu\""), "{out}");
    w.apply(cfg);
    w.converged(cfg);
    for args in [
        &["destroy", "-auto-approve"][..],
        &["destroy", "-auto-approve", "-refresh=false"],
    ] {
        age();
        let (code, out) = w.run(cfg, args);
        assert_eq!(code, 0, "{out}");
    }
}

#[test]
fn a_default_inside_a_set_element_comes_back() {
    let w = Workspace::new();
    let cfg = |proto: &str| {
        format!(
            "resource \"contract_evolved\" \"a\" {{\n name = \"a\"\n rule {{\n  port = \"80\"\n{proto}\n }}\n}}\n"
        )
    };
    w.apply(&cfg("  proto = \"udp\""));
    let out = w.apply(&cfg(""));
    assert!(out.contains("0 added, 1 changed"), "{out}");
    assert!(w.state().contains("\"proto\": \"tcp\""));
    w.converged(&cfg(""));
}

#[test]
fn a_draft_with_one_unknown_element_is_unknown_not_a_panic() {
    let w = Workspace::new();
    w.apply(&format!(
        "{UNKNOWN}resource \"contract_secret\" \"a\" {{\n name = \"a\"\n tags = [terraform_data.t.output]\n}}\n"
    ));
}

#[test]
fn secrets_stay_out_of_diagnostics_and_state() {
    let w = Workspace::new();
    let (code, out) = w.run(
        "resource \"contract_secret\" \"a\" {\n name = \"a\"\n pin = 987654\n}\n",
        &["validate"],
    );
    assert_ne!(code, 0);
    assert!(out.contains("does not fit"), "{out}");
    assert!(
        !out.contains("`: 987654") && !out.contains("987654 does"),
        "{out}"
    );

    let (code, out) = w.run(
        "resource \"contract_secret\" \"a\" {\n name = \"a\"\n}\n",
        &["import", "contract_secret.a", "a"],
    );
    assert_eq!(code, 0, "{out}");
    assert!(!w.state().contains("hunter2"));
}

#[test]
fn a_failed_ephemeral_open_deletes_what_it_created() {
    for (mode, error) in [
        ("error", "create failed"),
        ("panic", "create panicked"),
        ("forget", "did not set `id`"),
        ("forget optional", "did not set `extra`"),
        ("ok", ""),
    ] {
        let w = Workspace::new();
        let log = w.0.join("log");
        let cfg = format!(
            "ephemeral \"contract_temp\" \"a\" {{\n mode = \"{mode}\"\n log = {log:?}\n}}\n"
        );
        let (code, out) = w.run(&cfg, &["plan"]);
        assert_eq!(code == 0, mode == "ok", "{mode}: {out}");
        assert!(out.contains(error), "{mode}: {out}");
        let log = fs::read_to_string(log).unwrap();
        assert_eq!(log, "create\ndelete t-1\n", "{mode}");
    }
}

#[test]
fn an_unknown_provider_setting_is_not_mistaken_for_unset() {
    let w = Workspace::new();
    w.apply_fails(
        &format!(
            "{UNKNOWN}provider \"contract\" {{\n region = terraform_data.t.output\n}}\nresource \"contract_nullable\" \"a\" {{\n name = \"a\"\n}}\n"
        ),
        "`region`: value is not known yet",
    );
}
