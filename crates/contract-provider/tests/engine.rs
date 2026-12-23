//! Contracts between the runtime and Terraform core, checked by a real engine.

use std::fs;
use std::os::unix::fs::symlink;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

fn finished(out: Output) -> (i32, String) {
    let text = [out.stdout, out.stderr].concat();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&text).into_owned(),
    )
}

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

    fn command(&self, body: &str, args: &[&str]) -> Command {
        let header = "terraform {\n required_providers {\n  contract = { source = \"example/contract\" }\n }\n}\n";
        fs::write(self.0.join("main.tf"), format!("{header}{body}")).unwrap();
        let mut command = Command::new(self.1);
        command
            .args(args)
            .arg("-no-color")
            .current_dir(&self.0)
            .env("TF_CLI_CONFIG_FILE", self.0.join("tofurc"));
        command
    }

    /// Run the engine on `body`, returning its exit code and combined output.
    fn run(&self, body: &str, args: &[&str]) -> (i32, String) {
        let out = self.command(body, args).output();
        finished(out.expect("these tests require `tofu` and `terraform` on PATH (`nix develop`)"))
    }

    /// Like [`run`](Self::run), pressing Ctrl-C once `log` says that the provider is
    /// in the middle of something. A terminal sends that to the whole process group,
    /// the provider included.
    fn interrupt(&self, body: &str, args: &[&str], log: &Path) -> (i32, String) {
        self.during(body, args, log, |engine| {
            let interrupt = format!("kill -INT -- -{engine}");
            Command::new("sh").args(["-c", &interrupt]).status()
        })
    }

    /// Run the engine, and `act` on its process id once `log` exists.
    fn during(
        &self,
        body: &str,
        args: &[&str],
        log: &Path,
        act: impl Fn(u32) -> std::io::Result<ExitStatus>,
    ) -> (i32, String) {
        let child = self
            .command(body, args)
            .process_group(0)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !log.exists() {
            assert!(started.elapsed() < Duration::from_secs(60), "never started");
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(act(child.id()).unwrap().success());
        finished(child.wait_with_output().unwrap())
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
        assert!(!out.contains("failed to read"), "{mode}: {out}");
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

fn lease(mode: &str, log: &Path) -> String {
    // The result must also echo `host` the way the config spells it.
    format!(
        "ephemeral \"contract_lease\" \"a\" {{\n mode = \"{mode}\"\n log = {log:?}\n host = \"ABC\"\n}}\n"
    )
}

fn an_ephemeral_is_closed_exactly_once(engine: &'static str) {
    for (mode, error) in [
        ("ok", ""),
        ("forget", "did not set `token`"),
        ("error", "open failed"),
    ] {
        let w = Workspace::new(engine);
        let log = w.0.join("log");
        let (code, out) = w.run(&lease(mode, &log), &["plan"]);
        assert_eq!(code == 0, mode == "ok", "{mode}: {out}");
        assert!(out.contains(error), "{mode}: {out}");
        assert_eq!(fs::read_to_string(log).unwrap(), "open\nclose\n", "{mode}");
    }
}

fn a_failing_close_does_not_hide_why_open_failed(engine: &'static str) {
    let w = Workspace::new(engine);
    let log = w.0.join("log");
    let (code, out) = w.run(&lease("error twice", &log), &["plan"]);
    assert_ne!(code, 0);
    for part in ["open failed", "close failed", "the lease is flaky"] {
        assert!(out.contains(part), "{part:?} is missing: {out}");
    }
}

fn a_lease_is_renewed_while_in_use(engine: &'static str) {
    let w = Workspace::new(engine);
    let log = w.0.join("log");
    let user = "resource \"terraform_data\" \"user\" {\n provisioner \"local-exec\" {\n  command = \"sleep 4\"\n  environment = { TOKEN = ephemeral.contract_lease.a.token }\n }\n}\n";
    w.apply(&format!("{}{user}", lease("renew", &log)));
    let log = fs::read_to_string(log).unwrap();
    assert!(log.contains("renew\nrenew\n"), "{log}");
    assert!(log.ends_with("renew\nclose\n"), "{log}");
    assert_eq!(log.matches("open").count(), log.matches("close").count());
}

fn an_interrupted_open_is_closed(engine: &'static str) {
    let w = Workspace::new(engine);
    let log = w.0.join("log");
    let (code, out) = w.interrupt(&lease("hang", &log), &["plan"], &log);
    assert_ne!(code, 0, "{out}");
    assert_eq!(fs::read_to_string(log).unwrap(), "open\nclose\n", "{out}");
}

fn an_interrupted_create_keeps_its_object(engine: &'static str) {
    let w = Workspace::new(engine);
    let log = w.0.join("log");
    let cfg = format!("resource \"contract_slow\" \"a\" {{\n log = {log:?}\n}}\n");
    let (code, out) = w.interrupt(&cfg, &["apply", "-auto-approve"], &log);
    assert_ne!(code, 0, "{out}");
    assert!(out.contains("create interrupted"), "{out}");
    assert_eq!(fs::read_to_string(log).unwrap(), "create\ncancelled\n");
    assert!(w.state().contains("slow-1"), "orphaned: {}", w.state());
}

fn a_terminated_create_keeps_its_object(engine: &'static str) {
    let w = Workspace::new(engine);
    let log = w.0.join("log");
    let cfg = format!("resource \"contract_slow\" \"a\" {{\n log = {log:?}\n}}\n");
    // Only the provider, or the engine's `StopProvider` may win the race.
    let plugins = w.0.join("plugins");
    w.during(&cfg, &["apply", "-auto-approve"], &log, |_| {
        Command::new("pkill")
            .args(["-TERM", "-f"])
            .arg(&plugins)
            .status()
    });
    assert_eq!(fs::read_to_string(log).unwrap(), "create\ncancelled\n");
    assert!(w.state().contains("slow-1"), "orphaned: {}", w.state());
}

fn the_provider_exits_when_asked(engine: &'static str) {
    let w = Workspace::new(engine);
    let cfg = "resource \"contract_nullable\" \"a\" {\n name = \"a\"\n}\n";
    let out = w.command(cfg, &["plan"]).env("TF_LOG", "debug").output();
    let (code, out) = finished(out.unwrap());
    assert_eq!(code, 0, "{out}");
    // Otherwise it waits two seconds and kills it.
    assert!(!out.contains("failed to exit gracefully"), "{out}");
}

fn a_changed_computed_value_in_a_set_does_not_lose_the_spelling(engine: &'static str) {
    let w = Workspace::new(engine);
    let cfg = "resource \"contract_rules\" \"a\" {\n name = \"drifts\"\n rule {\n  host = \"ABC\"\n }\n rule {\n  host = \"DEF\"\n  proto = \"udp\"\n }\n}\n";
    w.apply(cfg);
    w.converged(cfg);
}

fn a_computed_value_that_is_null_in_a_set_does_not_lose_the_spelling(engine: &'static str) {
    let w = Workspace::new(engine);
    let cfg =
        "resource \"contract_rules\" \"a\" {\n name = \"a\"\n rule {\n  host = \"ABC\"\n }\n}\n";
    w.apply(cfg);
    let old = w.state().replace("\"id\": \"id-any-tcp\"", "\"id\": null");
    assert!(old.contains("\"id\": null"));
    fs::write(w.0.join("terraform.tfstate"), old).unwrap();
    w.converged(cfg);
}

fn a_refresh_that_forgets_is_an_error_however_the_rest_is_spelled(engine: &'static str) {
    for host in ["abc", "ABC"] {
        let w = Workspace::new(engine);
        let cfg = format!(
            "resource \"contract_rules\" \"a\" {{\n name = \"forgets\"\n rule {{\n  host = \"{host}\"\n }}\n}}\n"
        );
        w.apply(&cfg);
        let (_, out) = w.run(&cfg, &["plan"]);
        assert!(out.contains("did not set `rule."), "{host}: {out}");
    }
}

fn equal_blocks_inside_a_set_element_collapse(engine: &'static str) {
    let w = Workspace::new(engine);
    let cfg = "resource \"contract_nested\" \"a\" {\n name = \"a\"\n outer {\n  inner {\n   port = \"80\"\n  }\n  inner {\n   port = \"80\"\n   proto = \"tcp\"\n  }\n }\n}\n";
    w.apply(cfg);
    w.converged(cfg);
}

/// Needs a Terraform with experiments compiled in, named by `TERRAFORM_EXPERIMENTAL`:
/// `nix build .#terraform-experimental`.
#[test]
#[ignore = "needs an experimental Terraform build"]
fn a_state_store_holds_the_state() {
    let engine = std::env::var("TERRAFORM_EXPERIMENTAL").expect("TERRAFORM_EXPERIMENTAL");
    let w = Workspace::new(engine.leak());
    // `init` insists on locking the provider, which rules out `dev_overrides`.
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    let os = os.replace("macos", "darwin");
    let arch = arch.replace("x86_64", "amd64").replace("aarch64", "arm64");
    let mirror = w.0.join("mirror");
    let package = mirror.join(format!(
        "registry.terraform.io/example/contract/1.0.0/{os}_{arch}"
    ));
    fs::create_dir_all(&package).unwrap();
    fs::copy(
        env!("CARGO_BIN_EXE_contract-provider"),
        package.join("terraform-provider-contract_v1.0.0"),
    )
    .unwrap();
    fs::write(
        w.0.join("tofurc"),
        format!("provider_installation {{\n filesystem_mirror {{\n  path = {mirror:?}\n }}\n}}\n"),
    )
    .unwrap();

    let dir = w.0.join("states");
    let cfg = |count: u32| {
        // A megabyte each: enough of them don't fit in one chunk.
        format!(
            "terraform {{\n state_store \"contract_file\" {{\n  provider \"contract\" {{}}\n  dir = {dir:?}\n }}\n}}\n\
             resource \"contract_nullable\" \"a\" {{\n count = {count}\n name = join(\"\", [for i in range(1000) : format(\"%01000d\", i)])\n}}\n"
        )
    };
    let ok = |count: u32, args: &[&str]| {
        let (code, out) = w.run(&cfg(count), args);
        assert_eq!(code, 0, "{args:?}: {out}");
        out
    };
    ok(1, &["init", "-enable-pluggable-state-storage-experiment"]);
    ok(1, &["apply", "-auto-approve"]);
    assert!(!w.0.join("terraform.tfstate").exists(), "kept elsewhere");
    ok(12, &["apply", "-auto-approve"]);
    let size = fs::metadata(dir.join("default.tfstate")).unwrap().len();
    assert!(size > 12_000_000, "{size}");
    ok(12, &["plan", "-detailed-exitcode"]);

    ok(1, &["workspace", "new", "two"]);
    ok(1, &["apply", "-auto-approve"]);
    assert!(ok(1, &["workspace", "list"]).contains("* two"));
    ok(1, &["destroy", "-auto-approve"]);
    ok(1, &["workspace", "select", "default"]);
    ok(1, &["workspace", "delete", "two"]);
    assert!(!dir.join("two.tfstate").exists());

    // Every lock was released, and somebody else's is respected.
    let log = fs::read_to_string(dir.join("log")).unwrap();
    assert_eq!(
        log.matches("\nunlock").count(),
        log.matches("lock Op").count() + log.matches("lock state").count(),
        "{log}"
    );
    fs::write(dir.join("default.lock"), "someone else").unwrap();
    let (code, out) = w.run(&cfg(12), &["plan"]);
    assert_ne!(code, 0);
    assert!(out.contains("state is already locked"), "{out}");
}

fn a_data_source_echoes_the_configs_spelling(engine: &'static str) {
    let w = Workspace::new(engine);
    let out = w.apply(
        "data \"contract_host\" \"a\" {\n host = \"ABC\"\n}\noutput \"host\" {\n value = \"${data.contract_host.a.host}/${data.contract_host.a.ip}\"\n}\n",
    );
    assert!(out.contains("ABC/10.0.0.1"), "{out}");
}

fn a_resource_can_be_larger_than_a_grpc_default(engine: &'static str) {
    let w = Workspace::new(engine);
    let cfg = "resource \"contract_nullable\" \"a\" {\n name = join(\"\", [for i in range(1000) : format(\"%06000d\", i)])\n}\n";
    w.apply(cfg);
    w.converged(cfg);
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
    a_failing_close_does_not_hide_why_open_failed,
    a_lease_is_renewed_while_in_use,
    a_data_source_echoes_the_configs_spelling,
    a_resource_can_be_larger_than_a_grpc_default,
    an_interrupted_open_is_closed,
    an_interrupted_create_keeps_its_object,
    a_terminated_create_keeps_its_object,
    the_provider_exits_when_asked,
    a_changed_computed_value_in_a_set_does_not_lose_the_spelling,
    a_computed_value_that_is_null_in_a_set_does_not_lose_the_spelling,
    a_refresh_that_forgets_is_an_error_however_the_rest_is_spelled,
    equal_blocks_inside_a_set_element_collapse,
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
