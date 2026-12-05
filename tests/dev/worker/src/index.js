export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    if (url.pathname === "/cron") return new Response((await env.CACHE.get("cron")) ?? "none");
    return new Response("hello from a Workers project");
  },
  async scheduled(controller, env) {
    await env.CACHE.put("cron", controller.cron);
  },
};
