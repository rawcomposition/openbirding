import { execFileSync, spawn } from "node:child_process";
import { once } from "node:events";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { createServer } from "node:net";
import path from "node:path";
import { performance } from "node:perf_hooks";
import { setTimeout as sleep } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";
import { LIFE_LIST_CODES, LIFE_LIST_TOKEN, scenarios } from "./bench-api-scenarios.mjs";

const CHANGE_MIN_RATIO = 1.5;
const CHANGE_MIN_DELTA_MS = 10;
const SIZE_CHANGE_MIN_FRACTION = 0.01;
const DEFAULT_ROUNDS = 5;
const REQUEST_TIMEOUT_MS = 30_000;
const SERVER_READY_TIMEOUT_MS = 120_000;
const SERVER_STOP_TIMEOUT_MS = 5_000;
const MAX_INLINE_ARRAY_LENGTH = 3;
const LOCAL_HOSTS = ["localhost", "127.0.0.1"];
const API_PREFIX = "/api/v1";

const WEB_DIR = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const API_DIR = path.join(WEB_DIR, "api-rust");
const SERVER_BINARY = path.join(API_DIR, "target", "release", "openbirding-api");
const BENCH_DIR = path.join(WEB_DIR, ".bench");
const BASELINE_PATH = path.join(BENCH_DIR, "baseline.json");
const FAILING_FLAGS = ["SLOWER", "SIZE", "ERROR"];
const FLAGS = [...FAILING_FLAGS, "FASTER", "NEW"];

const log = (message) => process.stderr.write(`${message}\n`);

function parseOptions() {
  const { values } = parseArgs({
    options: {
      save: { type: "boolean", default: false },
      rounds: { type: "string", default: String(DEFAULT_ROUNDS) },
      filter: { type: "string" },
      url: { type: "string" },
    },
  });
  const rounds = Number(values.rounds);
  if (!Number.isInteger(rounds) || rounds < 1) throw new Error("--rounds must be a positive integer");
  if (values.save && values.filter) throw new Error("--save needs a full run, so it cannot be combined with --filter");
  return { ...values, rounds, url: values.url === undefined ? undefined : parseLocalUrl(values.url) };
}

function parseLocalUrl(raw) {
  const url = new URL(raw);
  if (url.protocol !== "http:" || !LOCAL_HOSTS.includes(url.hostname)) {
    throw new Error(`--url must be http://localhost or http://127.0.0.1, got ${raw}`);
  }
  return url.origin;
}

function selectScenarios(filter) {
  const ids = scenarios.map((scenario) => scenario.id);
  const duplicates = ids.filter((id, i) => ids.indexOf(id) !== i);
  if (duplicates.length) throw new Error(`Duplicate scenario ids: ${duplicates.join(", ")}`);
  const selected = scenarios.filter((scenario) => !filter || scenario.id.includes(filter));
  if (!selected.length) throw new Error(`No scenario id contains "${filter}"`);
  return selected;
}

const git = (...args) => execFileSync("git", args, { cwd: WEB_DIR, encoding: "utf8" }).trim();

function readRevision() {
  return `${git("rev-parse", "--short", "HEAD")}${git("status", "--porcelain") ? " (dirty)" : ""}`;
}

async function buildServer() {
  log("Building release server...");
  const cargo = execFileSync("rustup", ["which", "cargo"], { cwd: API_DIR, encoding: "utf8" }).trim();
  const build = spawn(cargo, ["build", "--release", "--locked", "--quiet"], {
    cwd: API_DIR,
    env: { ...process.env, PATH: `${path.dirname(cargo)}${path.delimiter}${process.env.PATH}` },
    stdio: ["ignore", "ignore", "pipe"],
  });
  const [output, [code]] = await Promise.all([build.stderr.toArray(), once(build, "exit")]);
  if (code !== 0) throw new Error(`cargo build failed\n${Buffer.concat(output)}`);
}

async function findFreePort() {
  const probe = createServer().listen(0);
  await once(probe, "listening");
  const { port } = probe.address();
  probe.close();
  await once(probe, "close");
  return port;
}

function startServer(port) {
  return spawn(SERVER_BINARY, ["serve"], {
    cwd: API_DIR,
    env: {
      ...process.env,
      PORT: String(port),
      SQLITE_DIR: WEB_DIR,
      SQLITE_FILENAME: "openbirding.db",
      RUST_LOG: "warn",
    },
    stdio: ["ignore", 2, 2],
    detached: true,
  });
}

const hasExited = (child) => child.exitCode !== null || child.signalCode !== null;

async function stopServer(server) {
  if (hasExited(server)) return;
  const exited = once(server, "exit");
  server.kill("SIGTERM");
  const stopped = await Promise.race([exited, sleep(SERVER_STOP_TIMEOUT_MS)]);
  if (!stopped) {
    server.kill("SIGKILL");
    await exited;
  }
}

async function waitUntilReady(baseUrl, server) {
  log(`Waiting for ${baseUrl} to load the occurrences index...`);
  const deadline = Date.now() + SERVER_READY_TIMEOUT_MS;
  while (Date.now() < deadline) {
    if (server && hasExited(server)) throw new Error("The API server exited before it was ready");
    const status = await requestJson(baseUrl, "GET", "/best-hotspots/status").catch((error) => {
      if (!server) throw error;
      return null;
    });
    if (status?.ready && status.zonesLoaded) return;
    if (status?.error) throw new Error(`Occurrences index unavailable: ${status.error}`);
    await sleep(250);
  }
  throw new Error("Timed out waiting for the API server");
}

function send(baseUrl, method, pathAndQuery, body) {
  return fetch(`${baseUrl}${API_PREFIX}${pathAndQuery}`, {
    method,
    headers: body === undefined ? {} : { "Content-Type": "application/json" },
    body,
    redirect: "error",
    signal: AbortSignal.timeout(REQUEST_TIMEOUT_MS),
  });
}

async function requestJson(baseUrl, method, pathname, body) {
  const response = await send(baseUrl, method, pathname, body && JSON.stringify(body));
  if (!response.ok) throw new Error(`${method} ${pathname} returned ${response.status}`);
  return response.json();
}

async function uploadLifeList(baseUrl) {
  const { token, matched } = await requestJson(baseUrl, "POST", "/best-hotspots/list", {
    species: LIFE_LIST_CODES.map((code) => ({ code })),
    fileName: "bench-api fixture",
  });
  if (matched !== LIFE_LIST_CODES.length) {
    log(`Warning: only ${matched} of ${LIFE_LIST_CODES.length} life list codes matched`);
  }
  return token;
}

function buildPath({ path: template, pathParams = {}, query }) {
  const filled = Object.entries(pathParams).reduce((result, [name, value]) => result.replace(`{${name}}`, value), template);
  return query ? `${filled}?${new URLSearchParams(query)}`.replaceAll("%2C", ",") : filled;
}

function buildRequest(scenario, listToken) {
  return {
    method: scenario.method,
    pathAndQuery: buildPath(scenario).replace(LIFE_LIST_TOKEN, listToken),
    body: scenario.body && JSON.stringify(scenario.body).replace(LIFE_LIST_TOKEN, listToken),
  };
}

function describeRequest(scenario) {
  const abbreviate = (_, value) =>
    Array.isArray(value) && value.length > MAX_INLINE_ARRAY_LENGTH ? `[${value.length} items]` : value;
  return [scenario.method, `${API_PREFIX}${buildPath(scenario)}`, JSON.stringify(scenario.body, abbreviate)].filter(Boolean).join(" ");
}

async function measure(baseUrl, { method, pathAndQuery, body }) {
  const start = performance.now();
  try {
    const response = await send(baseUrl, method, pathAndQuery, body);
    const { byteLength: bytes } = await response.arrayBuffer();
    const ms = performance.now() - start;
    return response.ok ? { ms, bytes } : { error: `HTTP ${response.status}` };
  } catch (error) {
    return { error: error.name === "TimeoutError" ? "timeout" : (error.cause?.code ?? error.message) };
  }
}

async function runScenarios(baseUrl, selected, listToken, rounds, isInterrupted) {
  const runs = selected.map((scenario) => ({
    scenario,
    request: buildRequest(scenario, listToken),
    min: Infinity,
  }));
  for (let pass = 0; pass <= rounds; pass++) {
    log(pass === 0 ? `Prewarming ${runs.length} scenarios...` : `Round ${pass}/${rounds}...`);
    for (const run of runs.filter((candidate) => !candidate.error)) {
      const sample = await measure(baseUrl, run.request);
      if (isInterrupted()) throw new Error("Interrupted");
      run.error = sample.error;
      run.bytes = sample.bytes;
      if (pass > 0) run.min = Math.min(run.min, sample.ms);
    }
  }
  return runs;
}

function readBaseline() {
  return existsSync(BASELINE_PATH) ? JSON.parse(readFileSync(BASELINE_PATH, "utf8")) : null;
}

function saveBaseline(results, revision, rounds) {
  const entries = results.map(({ scenario, min, bytes }) => [scenario.id, { min, bytes }]);
  const baseline = { revision, timestamp: new Date().toISOString(), rounds, results: Object.fromEntries(entries) };
  mkdirSync(BENCH_DIR, { recursive: true });
  writeFileSync(BASELINE_PATH, `${JSON.stringify(baseline, null, 2)}\n`);
}

const formatMs = (ms) => ms?.toFixed(1) ?? "-";

const isMuchSlower = (slow, fast) => slow >= fast * CHANGE_MIN_RATIO && slow - fast >= CHANGE_MIN_DELTA_MS;

function findFlags({ min, bytes, error }, baseline, base) {
  if (error) return { ERROR: error };
  if (!baseline) return {};
  if (!base) return { NEW: `${formatMs(min)} ms` };
  const timeChange = `${formatMs(base.min)} -> ${formatMs(min)} ms (${(min / base.min).toFixed(2)}x)`;
  const sizeChange = `${base.bytes.toLocaleString("en-US")} -> ${bytes.toLocaleString("en-US")} bytes`;
  return {
    SLOWER: isMuchSlower(min, base.min) && timeChange,
    FASTER: isMuchSlower(base.min, min) && timeChange,
    SIZE: Math.abs(bytes - base.bytes) > base.bytes * SIZE_CHANGE_MIN_FRACTION && sizeChange,
  };
}

function buildRow(result, baseline) {
  const { id, scale, usedBy } = result.scenario;
  const base = baseline?.results[id];
  return {
    id,
    scale,
    usedBy: usedBy.join(",") || "-",
    baseMs: formatMs(base?.min),
    minMs: result.error ? "-" : formatMs(result.min),
    flags: findFlags(result, baseline, base),
    request: describeRequest(result.scenario),
  };
}

function formatHeader(revision, baseline, { rounds, save }) {
  const formatDate = (timestamp) => new Date(timestamp).toLocaleString("sv-SE", { dateStyle: "short", timeStyle: "short" });
  const baselineText = baseline ? `baseline ${baseline.revision} saved ${formatDate(baseline.timestamp)}` : "no baseline";
  return `bench:api ${revision}, ${rounds} rounds, ${save ? "saving baseline" : baselineText}`;
}

function formatVerdict(rows, baseline, save) {
  const count = (flag) => rows.filter((row) => row.flags[flag]).length;
  const ran = `${rows.length === scenarios.length ? "" : `${rows.length} of `}${scenarios.length} scenarios`;
  const errors = `${count("ERROR")} ${count("ERROR") === 1 ? "error" : "errors"}`;
  if (save) return count("ERROR") ? `FAIL (baseline not saved, ${errors}; ${ran})` : `BASELINE SAVED (${ran})`;
  if (!baseline && !count("ERROR")) return `NO BASELINE (run with --save before making changes; ${ran})`;
  const outcome = FAILING_FLAGS.some(count) ? "FAIL" : "PASS";
  return `${outcome} (${count("SLOWER")} slower, ${count("SIZE")} size changed, ${errors}; ${count("FASTER")} faster, ${count("NEW")} new; ${ran})`;
}

function formatReport(rows, header, verdict) {
  const flagged = FLAGS.flatMap((flag) =>
    rows
      .filter((row) => row.flags[flag])
      .map((row) => `${flag} ${row.id}: ${row.flags[flag]}, ${row.usedBy}, ${row.scale}, ${row.request}`)
  );
  return [
    header,
    ["id", "used_by", "scale", "base_ms", "min_ms"].join("\t"),
    ...rows.map((row) => [row.id, row.usedBy, row.scale, row.baseMs, row.minMs].join("\t")),
    "",
    "scale a/b = hotspots with the species / hotspots in the region. used_by: BP = BirdPlan, OB = OpenBirding web client, - = neither.",
    `Differences under ${CHANGE_MIN_RATIO}x or under ${CHANGE_MIN_DELTA_MS} ms are noise: do not report them as regressions or improvements.`,
    "",
    ...(flagged.length ? [...flagged, ""] : []),
    `RESULT: ${verdict}`,
  ].join("\n");
}

async function main() {
  const options = parseOptions();
  const selected = selectScenarios(options.filter);
  const cleanups = [];
  let interrupted = false;
  let cleanupPromise;
  let report;
  const cleanUp = () => {
    cleanupPromise ??= (async () => {
      for (const cleanup of cleanups.reverse()) {
        await cleanup().catch((error) => log(`Cleanup failed: ${error.message}`));
      }
    })();
    return cleanupPromise;
  };
  for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"]) {
    process.on(signal, async () => {
      interrupted = true;
      await cleanUp();
      process.exit(1);
    });
  }

  try {
    let baseUrl = options.url;
    let server;
    if (!baseUrl) {
      await buildServer();
      const port = await findFreePort();
      if (interrupted) throw new Error("Interrupted");
      server = startServer(port);
      cleanups.push(() => stopServer(server));
      baseUrl = `http://127.0.0.1:${port}`;
    }
    await waitUntilReady(baseUrl, server);
    const listToken = await uploadLifeList(baseUrl);
    cleanups.push(() => requestJson(baseUrl, "DELETE", `/best-hotspots/list/${listToken}`));

    const revision = readRevision();
    const baseline = options.save ? null : readBaseline();
    const results = await runScenarios(baseUrl, selected, listToken, options.rounds, () => interrupted);
    const rows = results.map((result) => buildRow(result, baseline));
    const verdict = formatVerdict(rows, baseline, options.save);
    report = formatReport(rows, formatHeader(revision, baseline, options), verdict);
    const failed = verdict.startsWith("FAIL");
    if (options.save && !failed) saveBaseline(results, revision, options.rounds);
    if (failed) process.exitCode = 1;
  } finally {
    await cleanUp();
  }
  console.log(report);
}

main().catch((error) => {
  log(`bench:api failed: ${error.message}`);
  process.exitCode = 1;
});
