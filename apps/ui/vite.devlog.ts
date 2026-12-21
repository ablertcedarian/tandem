import { appendFileSync } from "node:fs";
import type { Plugin } from "vite";

/** Dev only: POST /__devlog appends the body (JSON lines) to $TANDEM_DEVLOG. */
export function devlog(): Plugin {
  return {
    name: "tandem-devlog",
    apply: "serve",
    configureServer(server) {
      const file = process.env.TANDEM_DEVLOG;
      if (!file) return;
      server.middlewares.use("/__devlog", (req, res) => {
        let body = "";
        req.on("data", (c) => (body += c));
        req.on("end", () => {
          appendFileSync(file, body.endsWith("\n") ? body : body + "\n");
          res.statusCode = 204;
          res.end();
        });
      });
    },
  };
}
