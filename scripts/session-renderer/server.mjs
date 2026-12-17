import { createServer } from "node:http";
import { connect } from "node:net";
import { listenOnUnix, loopbackProxy, shareUrl } from "./network.mjs";
import { NeedsReview, renderSession } from "./render.mjs";

const proxy = await loopbackProxy(
  process.env.SESSION_RENDERER_PROXY_SOCKET,
  connect,
);
let busy = false;
function json(response, status, value) {
  response
    .writeHead(status, { "Content-Type": "application/json" })
    .end(JSON.stringify(value));
}

const server = createServer(
  { maxHeaderSize: 4096, requestTimeout: 5_000 },
  async (request, response) => {
    if (request.method !== "POST" || request.url !== "/render")
      return json(response, 404, {});
    if (busy) return json(response, 503, { error: "Renderer busy." });
    busy = true;
    try {
      let payload = "";
      for await (const chunk of request) {
        if (payload.length + chunk.length > 2_048) {
          return json(response, 413, {
            error: "Render request exceeds the size limit.",
          });
        }
        payload += chunk.toString("utf8");
      }
      let input;
      try {
        input = JSON.parse(payload);
      } catch {
        return json(response, 400, { error: "Invalid render request." });
      }
      if (!shareUrl(input?.url))
        return json(response, 400, { error: "Invalid ChatGPT share URL." });
      json(response, 200, await renderSession(input.url, proxy.url));
    } catch (error) {
      if (error instanceof NeedsReview) {
        json(response, 422, { error: error.message });
      } else {
        console.error("Render job failed:", error?.message);
        json(response, 503, { error: "The share renderer did not finish." });
      }
    } finally {
      busy = false;
    }
  },
);
listenOnUnix(server, process.env.SESSION_RENDERER_SOCKET);
