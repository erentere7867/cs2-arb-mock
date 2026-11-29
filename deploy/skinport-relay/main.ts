// Read-only GET relay for Skinport's public catalogue endpoints on Deno Deploy.
// Only forwards GET /v1/items and GET /v1/sales/history to https://api.skinport.com.

const UPSTREAM = "https://api.skinport.com";
const ALLOWED_PATHS = new Set(["/v1/items", "/v1/sales/history"]);
const FORWARD_RESPONSE_HEADERS = [
  "content-type",
  "cache-control",
  "retry-after",
  "x-ratelimit-limit",
  "x-ratelimit-remaining",
  "x-ratelimit-reset",
];

Deno.serve(async (req: Request): Promise<Response> => {
  if (req.method !== "GET") {
    return new Response("Method Not Allowed", { status: 405 });
  }

  const incoming = new URL(req.url);
  if (!ALLOWED_PATHS.has(incoming.pathname)) {
    return new Response("Not Found", { status: 404 });
  }

  const target = new URL(incoming.pathname + incoming.search, UPSTREAM);
  const upstream = await fetch(target, {
    method: "GET",
    redirect: "manual",
    headers: {
      "accept": "application/json",
      "accept-encoding": "br",
      "user-agent": "cs2-arb-mock/0.1.0 (read-only)",
    },
  });

  // Deno's fetch() decompresses the upstream body stream automatically, so omit
  // content-encoding and content-length to avoid double-decompression downstream.
  const headers = new Headers();
  for (const name of FORWARD_RESPONSE_HEADERS) {
    const value = upstream.headers.get(name);
    if (value !== null) {
      headers.set(name, value);
    }
  }

  return new Response(upstream.body, {
    status: upstream.status,
    headers,
  });
});
