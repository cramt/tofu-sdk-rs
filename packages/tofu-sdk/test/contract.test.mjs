// Contracts between the TypeScript frontend and Terraform core, checked by a real
// engine: the counterpart of crates/contract-provider for what the JS boundary adds.

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const fixture = join(
  dirname(fileURLToPath(import.meta.url)),
  "fixtures",
  "contract-provider.cjs",
);

/** Run `body` in a throwaway workspace with the fixture provider installed. */
function inWorkspace(body) {
  const dir = mkdtempSync(join(tmpdir(), "tofu-sdk-contract-"));
  try {
    symlinkSync(fixture, join(dir, "terraform-provider-contract"));
    writeFileSync(
      join(dir, "tofurc"),
      `provider_installation {\n  dev_overrides { "example/contract" = "${dir}" }\n  direct {}\n}\n`,
    );
    const run = (config, ...args) => {
      writeFileSync(
        join(dir, "main.tf"),
        `terraform {\n  required_providers {\n    contract = { source = "example/contract" }\n  }\n}\n${config}`,
      );
      const r = spawnSync("tofu", [...args, "-no-color"], {
        cwd: dir,
        env: { ...process.env, TF_CLI_CONFIG_FILE: join(dir, "tofurc") },
        encoding: "utf8",
      });
      return { status: r.status, out: r.stdout + r.stderr };
    };
    body({
      run,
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
    assert.equal(apply(host("example.com")).status, 0);
    const same = run(host("Example.COM"), "plan", "-detailed-exitcode");
    assert.equal(same.status, 0, same.out);
    const other = run(host("example.org"), "plan", "-detailed-exitcode");
    assert.match(other.out, /must be replaced/);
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
