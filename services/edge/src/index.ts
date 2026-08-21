/**
 * Stream's control plane at the edge.
 *
 * The Worker is the stateless half: it verifies that a request is signed by
 * the identity it claims, and serves the two unauthenticated things a computer
 * needs before it has an identity at all (the installer and the binary).
 * Everything with state goes to the `Hub` Durable Object.
 *
 * The device header is *rebuilt* here rather than forwarded — the request that
 * reaches the Hub carries only headers this file chose, so a client cannot
 * assert its own device id by setting one.
 *
 * `services/api` is the reference implementation of the same protocol and is
 * where it is tested against real devices; see docs/service-api.md.
 */

import { authenticate, AuthError } from "./auth";
import { toHex } from "./base64";
import { ApiError } from "./errors";
import { download, installScript } from "./install";
import { Hub, type Env } from "./hub";

export { Hub };

export default {
  async fetch(request: Request, env: Env): Promise<Response> {
    const url = new URL(request.url);

    if (url.pathname === "/healthz") return new Response("ok");
    // `/i` keeps the command short enough to read in one line on a phone.
    if (url.pathname === "/i" || url.pathname === "/install.sh") return installScript(url.origin);
    if (url.pathname.startsWith("/dl/")) {
      return download(url.pathname, env.RELEASE_BASE) ?? new ApiError(404, "not_found", "no such download").response();
    }
    if (!url.pathname.startsWith("/v1/")) {
      return new ApiError(404, "not_found", "no such endpoint").response();
    }

    let caller;
    try {
      caller = authenticate(request.headers.get("authorization"), Math.floor(Date.now() / 1000));
    } catch (e) {
      const message = e instanceof AuthError ? e.message : "authentication failed";
      return ApiError.unauthorized(message).response();
    }

    // One object holds the whole control plane; see hub.ts for why.
    const stub = env.HUB.get(env.HUB.idFromName("v1"));
    const headers = new Headers();
    headers.set("x-stream-device", caller.deviceId);
    headers.set("x-stream-nonce", toHex(caller.nonce));
    headers.set("x-stream-origin", url.origin);
    const upgrade = request.headers.get("upgrade");
    if (upgrade) headers.set("upgrade", upgrade);
    const contentType = request.headers.get("content-type");
    if (contentType) headers.set("content-type", contentType);

    // Only forward a body when the method can have one: handing a GET (every
    // WebSocket upgrade is one) a body stream makes workerd read from a
    // request that is already answered.
    const hasBody = request.method !== "GET" && request.method !== "HEAD";
    return stub.fetch(
      new Request(request.url, { method: request.method, headers, body: hasBody ? request.body : null }),
    );
  },
} satisfies ExportedHandler<Env>;
