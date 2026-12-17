# Zhifou session renderer

The Lemmy import worker submits a public ChatGPT share URL over a Unix socket.
The renderer returns the original message ID and ordered Markdown and PNG
blocks. Lemmy verifies the message ID and uploads the figures through pict-rs
before publishing. The renderer does not receive post, database, or user
credentials.

The initial adapter handles a public rich share containing a single assistant
response. It preserves rendered headings, tables, lists, quotes, and code as
Markdown. Cards and diagrams are captured in place. Mermaid flowcharts use a
locally installed renderer. Unavailable or unrecognized visual content requires
review before publication.

## Installation on a systemd host

1. Use Node.js 22 or newer. Install the files and locked dependencies under
   `/opt/zhifou-session-renderer` with `npm ci --ignore-scripts`. Keep the
   directory owned by root and readable by the service accounts. Install the
   Playwright Chromium build and standard dependencies with
   `PLAYWRIGHT_BROWSERS_PATH=/opt/zhifou-session-renderer/browsers npx playwright-core install --with-deps chromium`.
   Install CJK fonts such as `fonts-noto-cjk` for the original Chinese labels.
2. Create unprivileged system users `zhifou-render` and `zhifou-render-egress`
   with matching private groups. Create a separate `zhifou-session` group for
   access to the renderer socket and add the Lemmy service account to it.
3. Install the four units from `systemd/` and enable
   `zhifou-session-renderer.socket`. Its service starts the egress socket as
   needed. The renderer's private network contains a loopback listener that
   forwards the browser through the egress Unix socket. The egress service
   resolves approved HTTPS hosts and connects to validated public IPv4
   addresses.
4. Set `LEMMY_SESSION_RENDERER_SOCKET=/run/zhifou-session-renderer.sock` in the
   Lemmy service environment. The import worker uses the configured pict-rs
   service for persistent media. Chromium must be able to start with its
   sandbox under the host's user-namespace and AppArmor configuration.

Before enabling public imports, exercise a known rich share on the Linux host.
Verify the renderer account can connect to the egress socket and cannot reach
the database, application sockets, or other network targets. Verify Chromium
starts with sandboxing enabled, the production pict-rs endpoint stores the
figures, and the final post shows all of them. Use renderer and egress logs for
rendering failures.

## Local verification

Run `npm test` for URL, egress, screenshot, and table regression tests. The two
Node services can listen on unique paths under a private temporary directory
using `SESSION_RENDERER_PROXY_SOCKET` and `SESSION_RENDERER_SOCKET`. To test an
installed Chrome locally, set `SESSION_RENDERER_CHROMIUM` to its executable.
A render request uses `POST /render` with a JSON `url` field. Point a local
Lemmy instance at the renderer socket to check the full import.
