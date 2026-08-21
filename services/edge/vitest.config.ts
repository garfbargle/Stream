import { defineConfig } from "vitest/config";
import { cloudflareTest } from "@cloudflare/vitest-pool-workers";

// Tests run inside workerd against the real Durable Object, not a stub: the
// pairing mailbox is a WebSocket state machine, and testing it against a fake
// would only prove the fake works.
export default defineConfig({
  plugins: [cloudflareTest({ wrangler: { configPath: "./wrangler.jsonc" } })],
});
