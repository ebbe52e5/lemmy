import { BlockList, createServer, isIPv4 } from "node:net";
import { lookup } from "node:dns/promises";

const SHARE_HOST = "chatgpt.com";
export const allowedHosts = new Set([
  SHARE_HOST,
  "cdn.oaistatic.com",
  "persistent.oaistatic.com",
]);

export function shareUrl(input) {
  if (typeof input !== "string" || input.length > 512) return null;
  try {
    const url = new URL(input);
    if (
      url.origin !== `https://${SHARE_HOST}` ||
      url.username ||
      url.password ||
      !/^\/(?:share|s)\/[a-zA-Z0-9_-]{1,128}\/?$/.test(url.pathname)
    )
      return null;
    return url.origin + url.pathname.replace(/\/$/, "");
  } catch {
    return null;
  }
}

const nonPublic = new BlockList();
for (const [address, prefix] of [
  ["0.0.0.0", 8],
  ["10.0.0.0", 8],
  ["100.64.0.0", 10],
  ["127.0.0.0", 8],
  ["169.254.0.0", 16],
  ["172.16.0.0", 12],
  ["192.0.0.0", 24],
  ["192.0.2.0", 24],
  ["192.88.99.0", 24],
  ["192.168.0.0", 16],
  ["198.18.0.0", 15],
  ["198.51.100.0", 24],
  ["203.0.113.0", 24],
  ["224.0.0.0", 4],
  ["240.0.0.0", 4],
]) {
  nonPublic.addSubnet(address, prefix);
}

export async function resolveUpstream(authority, resolve = lookup) {
  // Accept only an exact allowed host and HTTPS. IP literals and other CONNECT targets are rejected.
  const host = authority.endsWith(":443") ? authority.slice(0, -4) : "";
  if (!allowedHosts.has(host)) return null;
  const rows = await resolve(host, { family: 4, all: true });
  if (
    !rows.length ||
    rows.some(({ address }) => !isIPv4(address) || nonPublic.check(address))
  ) {
    return null;
  }
  return rows[0].address;
}

export function listenOnUnix(server, path) {
  if (
    process.env.LISTEN_PID === String(process.pid) &&
    process.env.LISTEN_FDS === "1"
  ) {
    server.listen({ fd: 3 });
  } else if (path) {
    // Local development uses a unique path. systemd owns socket paths in production.
    process.umask(0o077);
    server.listen(path);
  } else {
    throw new Error(
      "A systemd activation socket or a local socket path is required.",
    );
  }
}

export async function loopbackProxy(socketPath, connectUnix) {
  if (!socketPath)
    throw new Error("SESSION_RENDERER_PROXY_SOCKET is required.");
  // With PrivateNetwork=yes this loopback listener lives in the renderer's private namespace.
  const proxy = createServer((client) => {
    const upstream = connectUnix(socketPath);
    client.on("error", () => upstream.destroy());
    upstream.on("error", () => client.destroy());
    client.on("close", () => upstream.destroy());
    upstream.on("close", () => client.destroy());
    client.pipe(upstream).pipe(client);
  });
  await new Promise((resolve, reject) => {
    proxy.once("error", reject);
    proxy.listen(0, "127.0.0.1", resolve);
  });
  return { server: proxy, url: `http://127.0.0.1:${proxy.address().port}` };
}
