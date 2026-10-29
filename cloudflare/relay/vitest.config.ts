import { cloudflareTest } from "@cloudflare/vitest-plugin";
import { defineConfig } from "vitest/config";

export default defineConfig({
  plugins: [
    cloudflareTest({
      wrangler: { configPath: "./wrangler.jsonc" },
      miniflare: {
        bindings: {
          ORIGIN_URL: "https://origin.test",
          RELAY_ADMIN_HMAC: "test-secret",
          WAKE_ON_QUEUE: "true",
        },
      },
    }),
  ],
});
