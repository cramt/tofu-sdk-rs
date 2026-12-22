//! Contracts between the runtime and Terraform core, checked by a real engine.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

/// A throwaway config directory with the fixture provider installed.
struct Workspace(PathBuf, &'static str);

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Workspace {
    fn new(engine: &'static str) -> Self {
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
        Workspace(dir, engine)
    }

    /// Run the engine on `body`, returning its exit code and combined output.
    fn run(&self, body: &str, args: &[&str]) -> (i32, String) {
        let header = "terraform {\n required_providers {\n  contract = { source = \"example/contract\" }\n }\n}\n";
        fs::write(self.0.join("main.tf"), format!("{header}{body}")).unwrap();
        let out = Command::new(self.1)
            .args(args)
            .arg("-no-color")
            .current_dir(&self.0)
            .env("TF_CLI_CONFIG_FILE", self.0.join("tofurc"))
            .output()
            .expect("these tests require `tofu` and `terraform` on PATH (`nix develop`)");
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

fn a_null_computed_attribute_converges(engine: &'static str) {
    let w = Workspace::new(engine);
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

fn defaults_apply_whenever_config_is_unset(engine: &'static str) {
    let w = Workspace::new(engine);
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

fn replacement_keeps_configured_optional_computed_values(engine: &'static str) {
    let w = Workspace::new(engine);
    let ssd = "kind = \"ssd\"";
    w.apply(&machine("name = \"a\"\nsize = \"big\"", ssd));
    let renamed = machine("name = \"b\"\nsize = \"big\"", ssd);
    assert!(w.apply(&renamed).contains("eu/big/created as b"));
    w.converged(&renamed);
    // Unset again, the new object gets its own value, not the old object's.
    let out = w.apply(&machine("name = \"c\"", ssd));
    assert!(out.contains("eu/auto/created as c"), "{out}");
}

fn force_new_inside_a_block_replaces(engine: &'static str) {
    let w = Workspace::new(engine);
    w.apply(&machine("name = \"a\"", "kind = \"ssd\""));
    let relabel = w.apply(&machine("name = \"a\"", "kind = \"ssd\"\n  label = \"x\""));
    assert!(
        relabel.contains("0 added, 1 changed, 0 destroyed"),
        "{relabel}"
    );
    let swap = w.apply(&machine("name = \"a\"", "kind = \"hdd\"\n  label = \"x\""));
    assert!(swap.contains("1 added, 0 changed, 1 destroyed"), "{swap}");
}

fn an_integer_that_does_not_fit_fails_validation(engine: &'static str) {
    let w = Workspace::new(engine);
    let (code, out) = w.run(
        &machine("name = \"a\"\nport = 70000", "kind = \"ssd\""),
        &["validate"],
    );
    assert_ne!(code, 0);
    assert!(out.contains("number does not fit in `u16`"), "{out}");
}

fn a_forgotten_computed_value_is_an_error_not_an_empty_string(engine: &'static str) {
    let w = Workspace::new(engine);
    w.apply_fails(
        "resource \"contract_forgetful\" \"a\" {\n name = \"a\"\n}\n",
        "the provider did not set `arn`",
    );
    assert!(w.state().contains("contract_forgetful"), "still tracked");
}

const UNKNOWN: &str = "resource \"terraform_data\" \"t\" {\n input = \"Hello\"\n}\n";

fn a_quotient_attribute_can_become_unknown(engine: &'static str) {
    let w = Workspace::new(engine);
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

fn validation_waits_for_unknown_values_and_runs_unconfigured(engine: &'static str) {
    let w = Workspace::new(engine);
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

fn a_half_created_object_is_tracked_however_create_fails(engine: &'static str) {
    for (mode, error) in [
        ("error", "tagging failed"),
        ("panic", "tagging panicked"),
        ("hang", "create timed out"),
    ] {
        let w = Workspace::new(engine);
        w.apply_fails(&flaky(mode), error);
        let state = w.state();
        assert!(
            state.contains("i-123"),
            "{mode} orphaned the object:\n{state}"
        );
        assert!(state.contains("tainted"), "{mode}: {state}");
    }
}

fn private_state_survives_updates_and_failures(engine: &'static str) {
    let w = Workspace::new(engine);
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

fn state_from_before_a_default_existed_still_works(engine: &'static str) {
    let w = Workspace::new(engine);
    let cfg = "resource \"contract_evolved\" \"a\" {\n name = \"a\"\n}\n";
    let age = || {
        w.apply(cfg);
        let old = w.state().replace("\"region\": \"eu\"", "\"region\": null");
        assert!(old.contains("\"region\": null"));
        fs::write(w.0.join("terraform.tfstate"), old).unwrap();
    };
    age();
    // The handler adopts the default on refresh. Even without one, `force_new` must not
    // turn a new default into a replacement.
    w.converged(cfg);
    let (_, out) = w.run(cfg, &["plan", "-refresh=false"]);
    assert!(out.contains("+ region = \"eu\""), "{out}");
    assert!(out.contains("1 to change, 0 to destroy"), "{out}");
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

fn a_default_inside_a_set_element_comes_back(engine: &'static str) {
    let w = Workspace::new(engine);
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

fn a_draft_with_one_unknown_element_is_unknown_not_a_panic(engine: &'static str) {
    let w = Workspace::new(engine);
    w.apply(&format!(
        "{UNKNOWN}resource \"contract_secret\" \"a\" {{\n name = \"a\"\n tags = [terraform_data.t.output]\n}}\n"
    ));
}

fn secrets_stay_out_of_diagnostics_and_state(engine: &'static str) {
    let w = Workspace::new(engine);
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

fn a_failed_ephemeral_open_deletes_what_it_created(engine: &'static str) {
    for (mode, error) in [
        ("error", "create failed"),
        ("panic", "create panicked"),
        ("forget", "did not set `id`"),
        ("forget optional", "did not set `extra`"),
        ("ok", ""),
    ] {
        let w = Workspace::new(engine);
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

fn an_unknown_provider_setting_is_not_mistaken_for_unset(engine: &'static str) {
    let w = Workspace::new(engine);
    w.apply_fails(
        &format!(
            "{UNKNOWN}provider \"contract\" {{\n region = terraform_data.t.output\n}}\nresource \"contract_nullable\" \"a\" {{\n name = \"a\"\n}}\n"
        ),
        "`region`: value is not known yet",
    );
}

fn set_elements_keep_their_identity(engine: &'static str) {
    let w = Workspace::new(engine);
    let cfg = "resource \"contract_rules\" \"a\" {\n name = \"a\"\n rule {\n  host = \"ABC\"\n  cidr = \"any\"\n }\n rule {\n  proto = \"icmp\"\n }\n}\n";
    // Core can't tell from the config which rule is which; their ids must not swap.
    w.apply(cfg);
    w.converged(cfg);
    assert!(w.state().contains("\"host\": \"ABC\""), "spelling kept");
}

fn an_update_that_forgets_a_known_value_does_not_erase_it(engine: &'static str) {
    let w = Workspace::new(engine);
    let cfg =
        |name: &str| format!("resource \"contract_rules\" \"a\" {{\n name = \"{name}\"\n}}\n");
    w.apply(&cfg("a"));
    w.apply_fails(&cfg("b"), "did not set `id`");
    assert!(w.state().contains("rules-1"));
    let (code, out) = w.run(&cfg("b"), &["destroy", "-auto-approve"]);
    assert_eq!(code, 0, "{out}");
}

fn ambiguous(name: &str) -> String {
    format!(
        "resource \"contract_ambiguous\" \"a\" {{\n name = \"{name}\"\n rule {{\n  cidr = \"any\"\n }}\n rule {{\n  proto = \"icmp\"\n }}\n rule {{\n  cidr = \"any\"\n  mode = \"rw\"\n }}\n}}\n"
    )
}

fn ambiguous_set_elements_converge(engine: &'static str) {
    let w = Workspace::new(engine);
    w.apply(&ambiguous("a"));
    w.converged(&ambiguous("a"));
}

fn a_refresh_that_forgets_a_value_in_a_set_is_an_error(engine: &'static str) {
    let w = Workspace::new(engine);
    w.apply(&ambiguous("forgets"));
    let (code, out) = w.run(&ambiguous("forgets"), &["plan"]);
    assert_ne!(code, 0, "{out}");
    assert!(out.contains("the provider did not set `rule."), "{out}");
}

fn an_ephemeral_is_closed_exactly_once(engine: &'static str) {
    for (mode, error) in [
        ("ok", ""),
        ("forget", "did not set `token`"),
        ("error", "open failed"),
    ] {
        let w = Workspace::new(engine);
        let log = w.0.join("log");
        // The result must also echo `host` the way the config spells it.
        let cfg = format!(
            "ephemeral \"contract_lease\" \"a\" {{\n mode = \"{mode}\"\n log = {log:?}\n host = \"ABC\"\n}}\n"
        );
        let (code, out) = w.run(&cfg, &["plan"]);
        assert_eq!(code == 0, mode == "ok", "{mode}: {out}");
        assert!(out.contains(error), "{mode}: {out}");
        assert_eq!(fs::read_to_string(log).unwrap(), "open\nclose\n", "{mode}");
    }
}

/// The engines differ in what they enforce, so every contract runs on both.
macro_rules! on_each_engine {
    ($($test:ident),* $(,)?) => {
        mod tofu {
            $(#[test] fn $test() { super::$test("tofu") })*
        }
        mod terraform {
            $(#[test] fn $test() { super::$test("terraform") })*
        }
    };
}

on_each_engine!(
    an_ephemeral_is_closed_exactly_once,
    ambiguous_set_elements_converge,
    a_refresh_that_forgets_a_value_in_a_set_is_an_error,
    a_null_computed_attribute_converges,
    defaults_apply_whenever_config_is_unset,
    replacement_keeps_configured_optional_computed_values,
    force_new_inside_a_block_replaces,
    an_integer_that_does_not_fit_fails_validation,
    a_forgotten_computed_value_is_an_error_not_an_empty_string,
    a_quotient_attribute_can_become_unknown,
    validation_waits_for_unknown_values_and_runs_unconfigured,
    a_half_created_object_is_tracked_however_create_fails,
    private_state_survives_updates_and_failures,
    state_from_before_a_default_existed_still_works,
    a_default_inside_a_set_element_comes_back,
    a_draft_with_one_unknown_element_is_unknown_not_a_panic,
    secrets_stay_out_of_diagnostics_and_state,
    a_failed_ephemeral_open_deletes_what_it_created,
    an_unknown_provider_setting_is_not_mistaken_for_unset,
    set_elements_keep_their_identity,
    an_update_that_forgets_a_known_value_does_not_erase_it,
);
