const assert = require("node:assert/strict");
const { execFileSync, spawn } = require("node:child_process");
const { once } = require("node:events");
const { mkdtempSync, readFileSync, rmSync, writeFileSync } = require("node:fs");
const { createSecureServer } = require("node:http2");
const { tmpdir } = require("node:os");
const { join } = require("node:path");
const { createInterface } = require("node:readline");
const { test } = require("node:test");

function loopbackTls(dir) {
  const openssl = (...args) => execFileSync("openssl", args, { cwd: dir, stdio: "ignore" });
  openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
    "-subj", "/CN=Fixture CA", "-addext", "basicConstraints=critical,CA:TRUE",
    "-keyout", "ca.key", "-out", "ca.pem");
  openssl("req", "-newkey", "rsa:2048", "-nodes", "-subj", "/CN=localhost",
    "-keyout", "server.key", "-out", "server.csr");
  writeFileSync(join(dir, "extensions"), "subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n");
  openssl("x509", "-req", "-in", "server.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
    "-CAcreateserial", "-days", "1", "-extfile", "extensions", "-out", "server.pem");
  return { key: readFileSync(join(dir, "server.key")), cert: readFileSync(join(dir, "server.pem")) };
}

test("the packaged native scopes its HTTP/2 stream window to the required access server", { timeout: 45000 }, async t => {
  const dir = mkdtempSync(join(tmpdir(), "mcp-window-"));
  const calls = new Map([["/ordinary", []], ["/access", []]]);
  const sessions = new Set();
  const peer = createSecureServer(loopbackTls(dir));
  let child;
  t.after(async () => {
    if (child && child.exitCode === null && child.signalCode === null) {
      const exited = once(child, "exit");
      child.kill("SIGKILL");
      await exited;
    }
    for (const session of sessions) session.destroy();
    await new Promise(resolve => peer.close(resolve));
    rmSync(dir, { recursive: true, force: true });
  });
  peer.on("session", session => {
    sessions.add(session);
    session.once("close", () => sessions.delete(session));
  });
  peer.on("request", async (req, res) => {
    assert.equal(req.method, "POST");
    assert.equal(req.socket.alpnProtocol, "h2");
    const input = [];
    for await (const part of req) input.push(part);
    const { method, id } = JSON.parse(Buffer.concat(input));
    calls.get(req.url).push({ method, window: req.stream.session.remoteSettings.initialWindowSize });
    if (method === "notifications/initialized") {
      res.writeHead(202).end();
      return;
    }
    let result;
    if (method === "initialize") {
      result = { protocolVersion: "2025-06-18", capabilities: { tools: {} },
        serverInfo: { name: "fixture", version: "1" }, instructions: "" };
      const size = Buffer.byteLength(JSON.stringify({ jsonrpc: "2.0", id, result }));
      result.instructions = "x".repeat(128 * 1024 - size);
    } else {
      assert.equal(method, "tools/list");
      result = { tools: [] };
    }
    const body = Buffer.from(JSON.stringify({ jsonrpc: "2.0", id, result }));
    res.writeHead(200, { "content-type": "application/json", "content-length": body.length }).end(body);
  });
  peer.listen(0, "127.0.0.1");
  await once(peer, "listening");
  const origin = "https://127.0.0.1:" + peer.address().port;
  writeFileSync(join(dir, "config.toml"), [
    'model="fixture"', 'model_provider="fixture"', 'web_search="disabled"', 'approval_policy="never"',
    '[model_providers.fixture]', 'name="Fixture"', 'base_url="http://127.0.0.1:1/v1"',
    'wire_api="responses"', 'requires_openai_auth=false',
    '[mcp_servers.cma_access]', 'required=true', 'url="' + origin + '/access"',
    '[mcp_servers.ordinary]', 'required=true', 'url="' + origin + '/ordinary"',
  ].join("\n"));
  child = spawn(process.env.CMA_CODEX_TEST_BINARY, ["app-server"], {
    cwd: dir, stdio: ["pipe", "pipe", "ignore"], env: {
      PATH: process.env.PATH, HOME: dir, CODEX_HOME: dir,
      SSL_CERT_FILE: join(dir, "ca.pem"), CODEX_CA_CERTIFICATE: join(dir, "ca.pem"),
    },
  });
  const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  const send = frame => child.stdin.write(JSON.stringify({ jsonrpc: "2.0", ...frame }) + "\n");
  async function call(id, method, params) {
    send({ id, method, params });
    for (;;) {
      const { value, done } = await lines.next();
      assert.ok(!done, "app-server closed before " + method);
      const msg = JSON.parse(value);
      if (msg.id === id) {
        assert.equal(msg.error, undefined);
        return msg.result;
      }
    }
  }
  await call(1, "initialize", { clientInfo: { name: "fixture", version: "1" } });
  send({ method: "initialized" });
  const opened = await call(2, "thread/start", { cwd: dir });
  assert.ok(opened.thread.id);
  for (const [path, exchanges] of calls) {
    assert.deepEqual(exchanges.map(e => e.method), ["initialize", "notifications/initialized", "tools/list"]);
    const expected = path === "/access" ? 1024 : 2 * 1024 * 1024;
    for (const exchange of exchanges) {
      assert.equal(exchange.window, expected, path + " " + exchange.method + " stream window");
    }
  }
});
