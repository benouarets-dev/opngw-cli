// The Node API of opngw dev's integration test (its own `dev` command). Run once more with
// OPNGW_OBJECT_HOST=1 it is the class host of Room (the object protocol of opngw ADR-0121 §4,
// without the SDK).
const http = require("node:http");

const token = `Bearer ${process.env.OPNGW_INVOCATION_TOKEN}`;
const counts = new Map();

const host = (req, res) => {
  if (req.headers.authorization !== token) return res.writeHead(403).end();
  if (req.url === "/.opngw/v1/objects") {
    return res.end(JSON.stringify({ sdk: { language: "node", version: "test" }, classes: ["Room"] }));
  }
  if (req.url === "/.opngw/v1/objects/alarms") return res.end(JSON.stringify({ alarms: [] }));
  const m = req.url.match(/^\/\.opngw\/v1\/objects\/Room\/([0-9a-f]{64})\/rpc\/increment$/);
  if (!m) return res.writeHead(404).end();
  const n = (counts.get(m[1]) ?? 0) + 1;
  counts.set(m[1], n);
  res.writeHead(200, { "content-type": "application/json", "x-opngw-alarm": "none" });
  res.end(JSON.stringify({ result: n }));
};

const app = async (req, res) => {
  if (req.url === "/node") return res.end(`hello from node, ${process.env.API_KEY}`);
  if (req.url === "/node/mail") {
    const sent = await fetch(`${process.env.OPNGW_BINDINGS_URL}/v1/email/mail/messages`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ from: "app@devtest.example", to: ["you@example.com"], subject: "Hello from dev", text: "captured" }),
    });
    return res.writeHead(sent.status).end(await sent.text());
  }
  res.writeHead(404).end();
};

http
  .createServer(process.env.OPNGW_OBJECT_HOST === "1" ? host : app)
  .listen(Number(process.env.PORT), "127.0.0.1");
