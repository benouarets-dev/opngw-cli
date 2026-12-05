// The isolate of opngw dev's integration test.
export class Counter {
  constructor(state) {
    this.state = state;
  }
  async fetch() {
    const n = ((await this.state.storage.get("n")) ?? 0) + 1;
    await this.state.storage.put("n", n);
    return Response.json({ n });
  }
}

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    switch (url.pathname) {
      case "/kv":
        await env.CACHE.put("hello", "world");
        return new Response(await env.CACHE.get("hello"));
      case "/db": {
        await env.DB.prepare("CREATE TABLE IF NOT EXISTS t (n INTEGER)").run();
        await env.DB.prepare("INSERT INTO t (n) VALUES (?)").bind(1).run();
        return Response.json(await env.DB.prepare("SELECT count(*) AS c FROM t").first());
      }
      case "/counter":
        return env.counters.get(env.counters.idFromName("a")).fetch("http://counter/");
      case "/room": {
        const stub = env.rooms.get(env.rooms.idFromName("lobby"));
        return Response.json({ n: await stub.increment() });
      }
      case "/cron":
        return new Response((await env.CACHE.get("cron")) ?? "none");
      case "/queued":
        return new Response((await env.CACHE.get("queued")) ?? "none");
      case "/enqueue":
        await env.jobs.send({ hello: "queue" });
        return new Response("sent");
      default:
        return Response.json({ edge: true });
    }
  },
  async scheduled(event, env) {
    await env.CACHE.put("cron", event.cron);
  },
};
