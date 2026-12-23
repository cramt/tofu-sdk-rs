// Contracts between the TypeScript frontend and Terraform core, checked by a real
// engine: the counterpart of crates/contract-provider for what the JS boundary adds.

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test as nodeTest } from "node:test";
import { fileURLToPath } from "node:url";

const fixture = join(
  dirname(fileURLToPath(import.meta.url)),
  "fixtures",
  "contract-provider.cjs",
);

/** The engines differ in what they enforce, so every contract runs on both. */
let engine;
function test(name, body) {
  for (const e of ["tofu", "terraform"]) {
    nodeTest(`${name} (${e})`, () => {
      engine = e;
      body();
    });
  }
}

/** Run `body` in a throwaway workspace with the fixture provider installed. */
function inWorkspace(body) {
  const dir = mkdtempSync(join(tmpdir(), "tofu-sdk-contract-"));
  try {
    symlinkSync(fixture, join(dir, "terraform-provider-contract"));
    writeFileSync(
      join(dir, "tofurc"),
      `provider_installation {\n  dev_overrides { "example/contract" = "${dir}" }\n  direct {}\n}\n`,
    );
    const spawn = (config, command, ...args) => {
      writeFileSync(
        join(dir, "main.tf"),
        `terraform {\n  required_providers {\n    contract = { source = "example/contract" }\n  }\n}\n${config}`,
      );
      const r = spawnSync(command, args, {
        cwd: dir,
        env: { ...process.env, TF_CLI_CONFIG_FILE: join(dir, "tofurc") },
        encoding: "utf8",
        timeout: 60_000,
      });
      return { status: r.status, out: r.stdout + r.stderr };
    };
    const run = (config, ...args) => spawn(config, engine, ...args, "-no-color");
    // A Ctrl-C once `log` exists: it goes to the whole process group, provider included.
    const interrupt = (config, log, ...args) =>
      spawn(
        config,
        "bash",
        "-c",
        `set -m; "$@" & until [ -e "$0" ]; do sleep 0.1; done; kill -INT -- -$!; wait $!`,
        log,
        engine,
        ...args,
        "-no-color",
      );
    body({
      dir,
      run,
      interrupt,
      apply: (config) => run(config, "apply", "-auto-approve"),
      state: () => readFileSync(join(dir, "terraform.tfstate"), "utf8"),
    });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

const flaky = (mode) => `resource "contract_flaky" "a" {\n  mode = "${mode}"\n}\n`;

test("a half-created object is tracked", () => {
  for (const [mode, error] of [
    ["throws", /tagging failed/],
    ["forgets", /create produced an invalid value/],
  ]) {
    inWorkspace(({ apply, state }) => {
      const { status, out } = apply(flaky(mode));
      assert.notEqual(status, 0);
      assert.match(out, error);
      assert.match(state(), /i-123/, `${mode} orphaned the object`);
      assert.match(state(), /tainted/);
      // Refreshing the partial state must work, or it can never be replaced.
      const next = apply(flaky("ok"));
      assert.equal(next.status, 0, next.out);
      assert.match(next.out, /1 added, 0 changed, 1 destroyed/);
    });
  }
});

test("private state survives updates and failures", () => {
  inWorkspace(({ apply }) => {
    for (const [mode, status] of [["ok", 0], ["still ok", 0], ["throws", 1], ["ok again", 0]]) {
      const r = apply(flaky(mode));
      assert.equal(r.status, status, r.out);
    }
  });
});

test("hooks can tell unknown from unset", () => {
  inWorkspace(({ apply, run }) => {
    const unknown = `resource "terraform_data" "t" {\n  input = "x"\n}\nresource "contract_draft" "a" {\n  name = terraform_data.t.output\n}\n`;
    const r = apply(unknown);
    assert.equal(r.status, 0, r.out);
    const bad = run(`resource "contract_draft" "a" {\n  name = ""\n}\n`, "validate");
    assert.match(bad.out, /name must not be empty/);
  });
});

test("a semantically equal change to a forceNew quotient is a no-op", () => {
  inWorkspace(({ apply, run }) => {
    const host = (h) => `resource "contract_quotient" "a" {\n  host = "${h}"\n}\n`;
    const first = apply(host("Example.com"));
    assert.equal(first.status, 0, first.out);
    const same = run(host("Example.COM"), "plan", "-detailed-exitcode");
    assert.equal(same.status, 0, same.out);
    const other = run(host("example.org"), "plan", "-detailed-exitcode");
    assert.match(other.out, /must be replaced/);
  });
});

test("a default inside a nested object reaches the planner", () => {
  inWorkspace(({ apply, state }) => {
    const r = apply(`resource "contract_defaults" "a" {\n  cfg = { host = "h" }\n}\n`);
    assert.equal(r.status, 0, r.out);
    assert.match(state(), /"port": 80/);
  });
});

test("results are forgiving about spelling and defaults, not about lost values", () => {
  inWorkspace(({ apply, run, state }) => {
    const config = (name) =>
      `resource "contract_sloppy" "a" {\n  name = "${name}"\n  cfg = { host = "ABC" }\n  rules = [{ host = "h" }]\n}\n`;
    const r = apply(config("ok"));
    assert.equal(r.status, 0, r.out);
    assert.match(state(), /"host": "ABC"/);
    assert.match(state(), /"port": 80/);
    assert.equal(run(config("ok"), "plan", "-detailed-exitcode").status, 0);
  });
  inWorkspace(({ apply, run, state }) => {
    const config = `resource "contract_sloppy" "a" {\n  name = "forgets"\n  cfg = { host = "h" }\n}\n`;
    assert.equal(apply(config).status, 0);
    const refresh = run(config, "apply", "-refresh-only", "-auto-approve");
    assert.match(refresh.out, /read produced an invalid value/);
    assert.match(state(), /"id": "i-1"/, "the id survives a read that drops it");
  });
});

test("a reordered set gets its spelling back element by element", () => {
  inWorkspace(({ apply, run, state }) => {
    for (const rules of [
      `{ port = "80" }, { port = "80", host = "AAA" }`,
      `{ port = "80", host = "AAA" }, { port = "80" }`,
    ]) {
      const config = `resource "contract_reorders" "a" {\n  rule = [${rules}]\n}\n`;
      const r = apply(config);
      assert.equal(r.status, 0, r.out);
      assert.match(state(), /"host": "AAA"/);
      assert.equal(run(config, "plan", "-detailed-exitcode").status, 0);
      assert.equal(run(config, "destroy", "-auto-approve").status, 0);
    }
  });
});

test("set elements that a default makes equal are reported", () => {
  inWorkspace(({ run }) => {
    const config = (name) =>
      `resource "contract_duplicates" "a" {\n  ${name} = [{ port = "80" }, { port = "80", proto = "tcp" }]\n}\n`;
    // Even with a computed `id`: they only stay two while the provider numbers them.
    for (const name of ["plain", "tracked"]) {
      const { out } = run(config(name), "plan");
      assert.match(out, new RegExp(`\`${name}\` contains the same element twice`));
    }
  });
});

test("an ephemeral is closed exactly once, however open goes", () => {
  for (const [mode, ...errors] of [
    ["ok"],
    ["forgets", /open produced an invalid\s+value/],
    ["bad close", /open produced an invalid\s+value/, /close failed/],
  ]) {
    inWorkspace(({ dir, run }) => {
      const log = join(dir, "log");
      const r = run(
        `ephemeral "contract_lease" "a" {\n  log = "${log}"\n  mode = "${mode}"\n  host = "ABC"\n}\n`,
        "plan",
      );
      assert.equal(r.status === 0, errors.length === 0, r.out);
      for (const error of errors) assert.match(r.out, error);
      assert.equal(readFileSync(log, "utf8"), "open\nclose\n");
    });
  }
});

test("a create that times out or is interrupted keeps its object", () => {
  const config = (log, timeouts) =>
    `resource "contract_slow" "a" {\n  log = "${log}"\n${timeouts}}\n`;
  const kept = (state) => {
    assert.match(state, /slow-1/, "orphaned the object");
    assert.match(state, /ZXRhZy0x/, "lost the private state");
  };
  inWorkspace(({ dir, apply, state }) => {
    const r = apply(config(join(dir, "log"), '  timeouts {\n    create = "1s"\n  }\n'));
    assert.match(r.out, /create timed out/);
    kept(state());
  });
  inWorkspace(({ dir, interrupt, state }) => {
    const log = join(dir, "log");
    const r = interrupt(config(log, ""), log, "apply", "-auto-approve");
    assert.match(r.out, /create interrupted/);
    assert.equal(readFileSync(log, "utf8"), "create\ncancelled\n");
    kept(state());
  });
});

test("a call that starts after the interrupt knows about it", () => {
  inWorkspace(({ dir, interrupt }) => {
    const log = join(dir, "log");
    const config = `resource "contract_blocking" "a" {\n  log = "${log}"\n}\nresource "contract_slow" "a" {\n  log = "${dir}/slow"\n}\n`;
    const r = interrupt(config, log, "apply", "-auto-approve");
    assert.match(r.out, /create interrupted/);
  });
});

test("an interrupt is not the business of calls that are over", () => {
  inWorkspace(({ dir, interrupt }) => {
    const log = join(dir, "log");
    const r = interrupt(
      `resource "contract_listener" "a" {\n  log = "${dir}/done"\n}\nresource "contract_slow" "a" {\n  log = "${log}"\n  depends_on = [contract_listener.a]\n}\n`,
      log,
      "apply",
      "-auto-approve",
    );
    assert.match(r.out, /create interrupted/);
    assert.ok(!existsSync(join(dir, "done")), "a finished call was aborted");
  });
});

test("filling in unset values does not cost an element its spelling", () => {
  for (const rules of [
    `{ host = "ABC", proto = "tcp", cidr = "any" }, { host = "XYZ" }`,
    // One host, spelled two ways: only the port tells which is which.
    `{ host = "Abc", port = "443", proto = "tcp", cidr = "any" }, { host = "ABC", port = "80" }`,
  ]) {
    inWorkspace(({ apply, run }) => {
      const config = `resource "contract_fills_in" "a" {\n  rule = [${rules}]\n}\n`;
      const r = apply(config);
      assert.equal(r.status, 0, r.out);
      const plan = run(config, "plan", "-detailed-exitcode");
      assert.equal(plan.status, 0, plan.out);
    });
  }
});

test("the provider exits when asked", () => {
  inWorkspace(({ apply }) => {
    process.env.TF_LOG = "debug";
    try {
      const r = apply(`resource "contract_defaults" "a" {}\n`);
      assert.equal(r.status, 0, r.out);
      assert.doesNotMatch(r.out, /failed to exit gracefully/);
    } finally {
      delete process.env.TF_LOG;
    }
  });
});

test("a data source echoes the config's spelling", () => {
  inWorkspace(({ apply }) => {
    const r = apply(
      `data "contract_host" "a" {\n  host = "ABC"\n}\noutput "o" {\n  value = "\${data.contract_host.a.host}/\${data.contract_host.a.ip}"\n}\n`,
    );
    assert.match(r.out, /ABC\/10\.0\.0\.1/);
  });
});

test("a required write-only attribute survives an echoing read", () => {
  inWorkspace(({ apply, run, state }) => {
    const config = `resource "contract_secret" "a" {\n  name = "a"\n  password = "hunter2"\n}\n`;
    const r = apply(config);
    assert.equal(r.status, 0, r.out);
    assert.doesNotMatch(state(), /hunter2/);
    const again = run(config, "plan", "-detailed-exitcode");
    assert.equal(again.status, 0, again.out);
  });
});

test("an unknown provider setting is not mistaken for unset", () => {
  inWorkspace(({ run }) => {
    const r = run(
      `resource "terraform_data" "t" {\n  input = "x"\n}\nprovider "contract" {\n  region = terraform_data.t.output\n}\nresource "contract_draft" "a" {\n  name = "a"\n}\n`,
      "plan",
    );
    assert.match(r.out, /region is unknown, not unset/);
  });
});

test("a zod default applies whenever config is unset", () => {
  inWorkspace(({ apply, run }) => {
    const region = (line) =>
      `resource "contract_defaults" "a" {\n${line}\n}\noutput "region" {\n  value = contract_defaults.a.region\n}\n`;
    for (const [line, want] of [["", "eu"], ['region = "us"', "us"], ["", "eu"]]) {
      const r = apply(region(line));
      assert.equal(r.status, 0, r.out);
      assert.match(r.out, new RegExp(`region = "${want}"`));
    }
    assert.equal(run(region(""), "plan", "-detailed-exitcode").status, 0);
  });
});
