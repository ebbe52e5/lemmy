#!/usr/bin/env bash
# 本地开发：分别启动 lemmy 后端和 blorp 前端（各开一个终端）。
#
#   ./dev.sh backend    启动本地 Postgres、pict-rs、Session 渲染器和 Lemmy（http://127.0.0.1:8536）
#   ./dev.sh frontend   启动 blorp 的 Vite dev server，默认实例指向本地后端
#   ./dev.sh db-stop    停止本地 Postgres
#   ./dev.sh db-reset   停止并删除本地 Postgres 数据
#   ./dev.sh db-pull    从 prod pg_dump 一份，覆盖本地数据库（需先停掉本地后端）
#
# 后端首次启动会创建管理员账号 admin / $LEMMY_ADMIN_PASSWORD（默认见下方）。
# db-pull 之后库里是 prod 的站点和账号，用 prod 的账号密码登录；setup 里的 admin 不会再创建。
# 后端依赖 PostgreSQL 18、jq、Rust、Node.js 22+、FFmpeg、ImageMagick 和 ExifTool。
# 可用环境变量覆盖：LEMMY_PORT、LEMMY_ADMIN_PASSWORD、PICTRS_DEV_PORT、SESSION_RENDERER_CHROMIUM、BLORP_INSTANCE、PROD_SSH。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
LEMMY_DIR="$ROOT/lemmy"
BLORP_DIR="$ROOT/blorp"

LEMMY_PORT="${LEMMY_PORT:-8536}"
LEMMY_ADMIN_PASSWORD="${LEMMY_ADMIN_PASSWORD:-zhifou-dev-admin}"
# 用 127.0.0.1 而不是 localhost：blorp 的 normalizeInstance 要求主机名里有 "."。
LEMMY_HOST="127.0.0.1:$LEMMY_PORT"
BLORP_INSTANCE="${BLORP_INSTANCE:-http://$LEMMY_HOST}"
PROD_SSH="${PROD_SSH:-lorenzo-points-prod}"

# 本机默认的 Homebrew Postgres 14 跑不了 lemmy 的迁移，需要 18。
export PATH="/opt/homebrew/opt/postgresql@18/bin:$PATH"

# 与 lemmy/scripts/start_dev_db.sh（测试用，每次都会删库）分开：独立目录、端口 5433，
# 这样跑测试不会清掉开发数据，两者也能同时运行。
export PGDATA="$LEMMY_DIR/target/dev_local_pgdata"
export PGHOST="$LEMMY_DIR/target/dev_local_pgsock"
export PGPORT=5433
export PGUSER=postgres

db_running() {
  [[ -d $PGDATA ]] && pg_ctl status >/dev/null 2>&1
}

db_start() {
  if [[ ! -d $PGDATA ]]; then
    echo "==> 初始化本地 Postgres: $PGDATA"
    pg_ctl init --silent --options="--username=postgres --auth=trust --no-instructions"
  fi
  mkdir -p "$PGHOST"
  if ! db_running; then
    echo "==> 启动 Postgres（socket: ${PGHOST}, port: ${PGPORT}）"
    pg_ctl start --silent --wait -l "$PGDATA/server.log" \
      --options="-c listen_addresses= -c unix_socket_directories=$PGHOST -c port=$PGPORT"
  fi
  if ! psql -d postgres -tAc "SELECT 1 FROM pg_roles WHERE rolname='lemmy'" | grep -q 1; then
    psql -d postgres --quiet -c "CREATE USER lemmy WITH PASSWORD 'password' SUPERUSER;"
  fi
  if ! psql -d postgres -tAc "SELECT 1 FROM pg_database WHERE datname='lemmy'" | grep -q 1; then
    psql -d postgres --quiet -c "CREATE DATABASE lemmy WITH OWNER lemmy;"
  fi
}

db_stop() {
  if db_running; then
    echo "==> 停止 Postgres"
    pg_ctl stop --silent
  fi
}

db_pull() {
  if lsof -nP -iTCP:"$LEMMY_PORT" -sTCP:LISTEN >/dev/null 2>&1; then
    echo "本地 lemmy 还在 $LEMMY_PORT 端口运行，先 Ctrl-C 停掉再 db-pull" >&2
    exit 1
  fi
  db_start

  local dump="$LEMMY_DIR/target/prod_db.dump"
  echo "==> 从 $PROD_SSH 导出 prod 数据库（只读 pg_dump）"
  # 与 /srv/zhifou/backup.sh 同样的方式；-Fc 自定义格式便于 pg_restore
  ssh -o ServerAliveInterval=15 "$PROD_SSH" \
    'cd /srv/zhifou && docker compose exec -T postgres pg_dump -U lemmy -Fc lemmy' >"$dump.tmp"
  mv "$dump.tmp" "$dump"
  echo "==> 已下载 $(du -h "$dump" | cut -f1)，覆盖本地数据库"

  dropdb --force --if-exists lemmy
  createdb -O lemmy lemmy
  pg_restore --no-owner --no-acl -U lemmy -d lemmy --exit-on-error "$dump"

  # 本地实例不能冒充 prod 对外联邦：关掉联邦；换掉从 prod 拷来的 JWT 密钥，
  # 免得本地签发的 token 在 prod 上也有效。
  psql -U lemmy -d lemmy --quiet -c "UPDATE local_site SET federation_enabled = false;" \
    -c "UPDATE secret SET jwt_secret = gen_random_uuid()::text;"
  rm -f "$dump"
  echo "==> 完成。用 ./dev.sh backend 启动（会自动跑本地分支比 prod 多出的迁移）"
}

wait_for_service() {
  local name="$1" pid="$2" attempt
  shift 2
  for ((attempt = 0; attempt < 60; attempt++)); do
    kill -0 "$pid" 2>/dev/null || break
    if curl --silent --noproxy '*' --max-time 1 --output /dev/null "$@"; then
      return
    fi
    sleep 0.25
  done
  echo "${name} 启动失败，请检查上方日志。" >&2
  return 1
}

stop_backend() {
  if ((${#backend_pids[@]})); then
    kill "${backend_pids[@]}" 2>/dev/null || true
    wait "${backend_pids[@]}" 2>/dev/null || true
  fi
  rm -f "$backend_socket_dir/egress.sock" "$backend_socket_dir/render.sock"
  rmdir "$backend_socket_dir"
}

# The zhifou.io Lemmy fork renders Session imports and stores their images in pict-rs.
backend() {
  local dev_tools="$LEMMY_DIR/target/dev_tools"
  export PATH="$dev_tools/bin:$dev_tools/exiftool:$PATH"
  local dependency
  for dependency in jq curl node npm cargo ffmpeg convert exiftool; do
    command -v "$dependency" >/dev/null || { echo "需要 ${dependency}" >&2; exit 1; }
  done
  if ! node -e 'process.exit(process.versions.node.split(".")[0] >= 22 ? 0 : 1)'; then
    echo "Session 渲染器需要 Node.js 22 或更新版本。" >&2
    exit 1
  fi

  local renderer="$LEMMY_DIR/scripts/session-renderer"
  local pictrs_dir="$LEMMY_DIR/target/dev_local_pictrs"
  local pictrs_port="${PICTRS_DEV_PORT:-19732}"
  local pictrs_address="127.0.0.1:$pictrs_port"
  local pictrs_bin chrome pictrs_key encoded_host config
  local port
  for port in "$LEMMY_PORT" "$pictrs_port"; do
    if lsof -nP -iTCP:"$port" -sTCP:LISTEN >/dev/null 2>&1; then
      echo "本地端口 $port 已被占用，请先停止占用该端口的服务。" >&2
      exit 1
    fi
  done
  if ! pictrs_bin="$(command -v pict-rs)"; then
    pictrs_bin="$dev_tools/bin/pict-rs"
    if [[ ! -x $pictrs_bin ]]; then
      cargo install --locked --version '=0.5.25' --root "$dev_tools" pict-rs
    fi
  fi

  if [[ ! -f $renderer/node_modules/.package-lock.json || $renderer/package-lock.json -nt $renderer/node_modules/.package-lock.json ]]; then
    npm --prefix "$renderer" ci --ignore-scripts
  fi
  chrome="${SESSION_RENDERER_CHROMIUM:-}"
  if [[ -z $chrome ]]; then
    if [[ -x '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome' ]]; then
      chrome='/Applications/Google Chrome.app/Contents/MacOS/Google Chrome'
    else
      chrome="$(command -v chromium || command -v chromium-browser || command -v google-chrome || true)"
    fi
  fi
  export PLAYWRIGHT_BROWSERS_PATH="$dev_tools/browsers"
  if [[ -z $chrome ]]; then
    chrome="$(cd "$renderer" && node -p 'require("playwright-core").chromium.executablePath()')"
    if [[ ! -x $chrome ]]; then
      "$renderer/node_modules/.bin/playwright-core" install chromium
    fi
  fi
  if [[ ! -x $chrome ]]; then
    echo "找不到可执行的 Chromium：$chrome" >&2
    exit 1
  fi

  db_start
  backend_socket_dir="$(mktemp -d /tmp/zhifou-dev.XXXXXX)"
  backend_pids=()
  trap stop_backend EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM

  echo "==> 启动 Session 渲染器"
  env -i PATH="$PATH" SESSION_RENDERER_PROXY_SOCKET="$backend_socket_dir/egress.sock" node "$renderer/egress.mjs" &
  backend_pids+=("$!")
  wait_for_service 'Session 出站代理' "$!" --unix-socket "$backend_socket_dir/egress.sock" http://localhost/
  env -i PATH="$PATH" HOME="$HOME" TMPDIR="${TMPDIR:-/tmp}" \
    SESSION_RENDERER_PROXY_SOCKET="$backend_socket_dir/egress.sock" \
    SESSION_RENDERER_SOCKET="$backend_socket_dir/render.sock" SESSION_RENDERER_CHROMIUM="$chrome" \
    node "$renderer/server.mjs" &
  backend_pids+=("$!")
  wait_for_service 'Session 渲染器' "$!" --unix-socket "$backend_socket_dir/render.sock" http://localhost/

  mkdir -p "$pictrs_dir"
  pictrs_key="$(node -p 'require("node:crypto").randomBytes(24).toString("hex")')"
  cat >"$pictrs_dir/config.toml" <<EOF
[server]
address = "$pictrs_address"
api_key = "$pictrs_key"
temporary_directory = $(jq -n --arg path "$pictrs_dir/tmp" '$path')
[repo]
type = "sled"
path = $(jq -n --arg path "$pictrs_dir/repo" '$path')
export_path = $(jq -n --arg path "$pictrs_dir/exports" '$path')
[store]
type = "filesystem"
path = $(jq -n --arg path "$pictrs_dir/media" '$path')
EOF
  echo "==> 启动 pict-rs: http://$pictrs_address"
  "$pictrs_bin" -c "$pictrs_dir/config.toml" run &
  backend_pids+=("$!")
  wait_for_service 'pict-rs' "$!" --fail "http://$pictrs_address/healthz"

  encoded_host="$(printf %s "$PGHOST" | jq -sRr @uri)"
  config="$LEMMY_DIR/target/dev_local_config.hjson"
  cat >"$config" <<EOF
{
  hostname: "$LEMMY_HOST"
  port: $LEMMY_PORT
  tls_enabled: false
  database: {
    connection: "postgresql://lemmy:password@$encoded_host:$PGPORT/lemmy"
  }
  pictrs: {
    url: "http://$pictrs_address/"
    api_key: "$pictrs_key"
  }
  setup: {
    admin_username: "admin"
    admin_password: "$LEMMY_ADMIN_PASSWORD"
    site_name: "zhifou dev"
    bootstrap_instances: []
  }
}
EOF

  echo "==> 启动 lemmy: http://${LEMMY_HOST} （Ctrl-C 退出，Postgres 继续运行，用 ./dev.sh db-stop 停止）"
  cd "$LEMMY_DIR"
  # 不往外发 ActivityPub 活动：db-pull 后库里有 prod 的实例私钥和订阅关系
  LEMMY_CONFIG_LOCATION="$config" LEMMY_DISABLE_ACTIVITY_SENDING=true RUST_BACKTRACE=1 \
    LEMMY_SESSION_RENDERER_SOCKET="$backend_socket_dir/render.sock" cargo run &
  backend_pids+=("$!")
  wait "$!"
}

frontend() {
  cd "$BLORP_DIR"
  [[ -d node_modules ]] || pnpm install
  echo "==> 启动 blorp，默认实例: ${BLORP_INSTANCE}"
  REACT_APP_DEFAULT_INSTANCE="$BLORP_INSTANCE" \
    REACT_APP_LOCK_TO_DEFAULT_INSTANCE=1 \
    exec pnpm dev
}

case "${1:-}" in
  backend) backend ;;
  frontend) frontend ;;
  db-stop) db_stop ;;
  db-pull) db_pull ;;
  db-reset)
    db_stop
    rm -rf "$PGDATA" "$PGHOST"
    echo "==> 已删除本地数据库"
    ;;
  *)
    sed -n '2,13p' "$0" | sed 's/^# \{0,1\}//'
    exit 1
    ;;
esac
