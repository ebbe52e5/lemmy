import { createServer } from "node:http";
import { connect } from "node:net";
import { listenOnUnix, resolveUpstream } from "./network.mjs";

const MAX_TUNNELS = 32;
let active = 0;
const proxy = createServer(
  { maxHeaderSize: 4096, requestTimeout: 5_000 },
  (_req, res) => {
    res.writeHead(405).end();
  },
);
proxy.on("connect", async (req, client, head) => {
  const close = () => client.destroy();
  client.on("error", close);
  if (active >= MAX_TUNNELS || head.length > 32_768) {
    close();
    return;
  }
  active++;
  client.once("close", () => active--);
  client.setTimeout(15_000, close);
  try {
    const address = await resolveUpstream(req.url);
    if (!address || client.destroyed) {
      if (!client.destroyed)
        client.end("HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n");
      return;
    }
    // Connect to the IP we validated. The browser performs TLS verification for the original host.
    const upstream = connect({ host: address, port: 443, family: 4 });
    client.once("close", () => upstream.destroy());
    upstream.on("error", close);
    upstream.on("close", close);
    upstream.setTimeout(30_000, () => upstream.destroy());
    upstream.once("connect", () => {
      client.write("HTTP/1.1 200 Connection Established\r\n\r\n");
      if (head.length) upstream.write(head);
      client.pipe(upstream).pipe(client);
    });
  } catch {
    close();
  }
});

listenOnUnix(proxy, process.env.SESSION_RENDERER_PROXY_SOCKET);
