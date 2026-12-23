#!/usr/bin/env node
// Fixture for contract.test.mjs: one resource per contract with a real engine.
const { appendFileSync } = require("node:fs");
const { z } = require("zod");
const { Provider, UNKNOWN, isKnown } = require("../../dist/index.js");

new Provider()
  .config({
    schema: z.object({ region: z.string().optional() }),
    async configure(config) {
      if (config.region === UNKNOWN) throw new Error("region is unknown, not unset");
    },
  })
  // Fails after the remote object exists.
  .resource("contract_flaky", {
    schema: z.object({
      mode: z.string(),
      id: z.string().meta({ computed: true }),
      tag: z.string().meta({ computed: true }),
    }),
    async create(planned, ctx) {
      const id = "i-123";
      ctx.setPrivate("etag-1");
      if (planned.mode === "forgets") return { ...planned, id };
      ctx.checkpoint({ ...planned, id });
      if (planned.mode === "throws") throw new Error("tagging failed");
      return { ...planned, id, tag: "tagged" };
    },
    // Echoes, as many do: must accept what a checkpoint left null.
    async read(current) {
      return { ...current };
    },
    async update(planned, _prior, ctx) {
      if (ctx.private !== "etag-1") throw new Error("private state was lost");
      if (planned.mode === "throws") throw new Error("update failed");
      return planned;
    },
  })
  // Tells unknown from unset, in both hooks that can see either.
  .resource("contract_draft", {
    schema: z.object({ name: z.string(), note: z.string().optional() }),
    async create(planned) {
      return planned;
    },
    validate(config) {
      if (config.note !== null) throw new Error("note is unset, not unknown");
      if (config.name !== UNKNOWN && !isKnown(config.name)) throw new Error("name is set");
      return config.name === "" ? [{ summary: "name must not be empty" }] : [];
    },
    async modifyPlan(_prior, proposed) {
      if (proposed.name === null) throw new Error("unknown name arrived as null");
    },
  })
  // A quotient (case-insensitive) that forces replacement.
  .resource("contract_quotient", {
    schema: z.object({
      host: z
        .string()
        .transform((s) => s.toLowerCase())
        .meta({ forceNew: true }),
      id: z.string().meta({ computed: true }),
    }),
    async create(planned) {
      // Return the canonical form, as an API would.
      return { host: planned.host.toLowerCase(), id: `id-${planned.host}` };
    },
  })
  // `.optional()` and `.default()` round-trip through a handler that returns its input.
  .resource("contract_defaults", {
    schema: z.object({
      region: z.string().default("eu"),
      note: z.string().optional(),
      tags: z.set(z.string()).default(new Set(["a"])),
      cfg: z.object({ port: z.number().default(80), host: z.string() }).optional(),
    }),
    async create(planned) {
      if ("note" in planned) throw new Error("an unset optional must be absent");
      return planned;
    },
    async update(planned) {
      return planned;
    },
  })
  // Respells a nested quotient, drops an element's default, and forgets on refresh.
  .resource("contract_sloppy", {
    schema: z.object({
      name: z.string(),
      id: z.string().meta({ computed: true }),
      cfg: z.object({ host: z.string().transform((s) => s.toLowerCase()) }),
      rules: z.array(z.object({ host: z.string(), port: z.number().default(80) })).optional(),
    }),
    async create(planned) {
      return {
        ...planned,
        id: "i-1",
        cfg: { host: planned.cfg.host.toLowerCase() },
        rules: planned.rules?.map((r) => ({ host: r.host })),
      };
    },
    async read({ id, ...rest }) {
      return rest.name === "forgets" ? rest : { ...rest, id };
    },
    async delete(prior) {
      if (!prior.id) throw new Error("no id to delete");
    },
  })
  // An API that lowercases hosts and returns a set in its own order.
  .resource("contract_reorders", {
    schema: z.object({
      rule: z
        .array(
          z.object({
            port: z.string(),
            host: z.string().transform((s) => s.toLowerCase()).optional(),
            id: z.string().meta({ computed: true }),
          }),
        )
        .meta({ set: true }),
    }),
    async create(planned) {
      const rule = planned.rule.map((r, i) => ({ ...r, host: r.host?.toLowerCase(), id: `${i}` }));
      return { rule: rule.reverse() };
    },
    // Computed values change with every refresh, until all elements look alike.
    async read({ rule }) {
      return {
        rule: rule.map((r) => ({ ...r, host: r.host?.toLowerCase(), id: "same" })).reverse(),
      };
    },
  })
  // Elements that a default can make equal, with and without a computed field.
  .resource("contract_duplicates", {
    schema: z.object({
      tracked: z
        .array(
          z.object({
            port: z.string(),
            proto: z.string().default("tcp"),
            id: z.string().meta({ computed: true }),
          }),
        )
        .optional()
        .meta({ set: true }),
      plain: z
        .array(z.object({ port: z.string(), proto: z.string().default("tcp") }))
        .optional()
        .meta({ set: true }),
    }),
    async create(planned) {
      return { ...planned, tracked: planned.tracked?.map((r, i) => ({ ...r, id: `${i}` })) };
    },
  })
  .ephemeral("contract_lease", {
    schema: z.object({
      log: z.string(),
      mode: z.string(),
      host: z.string().transform((s) => s.toLowerCase()),
      token: z.string().meta({ computed: true }),
    }),
    async open({ log, mode, host }) {
      appendFileSync(log, "open\n");
      const result = { log, mode, host: host.toLowerCase() };
      if (mode === "ok") result.token = "t";
      return { result, private: JSON.stringify({ log, mode }) };
    },
    // Not async, as plain JS may do it.
    close(handle) {
      const { log, mode } = JSON.parse(handle);
      appendFileSync(log, "close\n");
      if (mode === "bad close") throw new Error("close failed");
    },
  })
  .dataSource("contract_host", {
    schema: z.object({
      host: z.string().transform((s) => s.toLowerCase()),
      ip: z.string().meta({ computed: true }),
    }),
    async read({ host }) {
      return { host: host.toLowerCase(), ip: "10.0.0.1" };
    },
  })
  // An API that fills in what the config leaves unset.
  .resource("contract_fills_in", {
    schema: z.object({
      rule: z
        .array(
          z.object({
            host: z.string().transform((s) => s.toLowerCase()).meta({ forceNew: true }),
            port: z.string().optional(),
            proto: z.string().optional().meta({ computed: true }),
            cidr: z.string().optional().meta({ computed: true }),
          }),
        )
        .meta({ set: true }),
    }),
    async create({ rule }) {
      return {
        rule: rule.map((r) => ({
          host: r.host.toLowerCase(),
          port: r.port,
          proto: r.proto ?? "tcp",
          cidr: r.cidr ?? "any",
        })),
      };
    },
  })
  // Leaves a listener behind that must not fire once it is done.
  .resource("contract_listener", {
    schema: z.object({ log: z.string() }),
    async create(planned, ctx) {
      ctx.signal.addEventListener("abort", () => appendFileSync(planned.log, "stale\n"));
      return planned;
    },
  })
  // Blocks JS until the interrupt is long since sent, with another call waiting.
  .resource("contract_blocking", {
    schema: z.object({ log: z.string() }),
    async create(planned) {
      appendFileSync(planned.log, "blocking\n");
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 2000);
      return planned;
    },
  })
  // Creates an object, then waits until it times out or is told to stop.
  .resource("contract_slow", {
    schema: z.object({
      log: z.string(),
      id: z.string().meta({ computed: true }),
      timeouts: z.object({ create: z.string().optional() }).optional().meta({ block: true }),
    }),
    async create(planned, ctx) {
      ctx.setPrivate("etag-1");
      ctx.checkpoint({ ...planned, id: "slow-1" });
      appendFileSync(planned.log, "create\n");
      if (!ctx.cancelled) {
        await new Promise((resolve) => ctx.signal.addEventListener("abort", resolve));
      }
      if (!ctx.cancelled) throw new Error("ctx.cancelled is stale");
      appendFileSync(planned.log, "cancelled\n");
      throw new Error("create interrupted");
    },
  })
  .resource("contract_secret", {
    schema: z.object({ name: z.string(), password: z.string().meta({ writeOnly: true }) }),
    async create(planned) {
      if (planned.password !== "hunter2") throw new Error("create needs the password");
      return planned;
    },
    async read(current) {
      return { ...current };
    },
  })
  .serve();
