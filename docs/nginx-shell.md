# 终端 WebSocket 排查

集群页、VM 详情「运维」和 Gemini 账号详情「启动 Gemini」都通过浏览器 WebSocket 打开终端。nginx 没把 `Upgrade` 原样交给 Node 时，面板显示「已断开」或「连接失败」，xterm 资源本身仍可能是 200。

终端路径：

| 页面 | 路径 |
|---|---|
| 集群节点 | `/api/panel/cluster/nodes/<id>/shell` |
| 槽运维 | `/api/panel/vms/<id>/shell` |
| Gemini | `/api/panel/gemini/environments/<id>/terminal/ws` |

握手不使用 `Authorization`。面板先 `POST` 对应的 `shell-ticket`（Gemini 使用 `terminal-ticket`），再把短时、一次性的 `ticket` 放在 WebSocket 查询串上。ticket 用过或过期再握手，返回 401。

## 正确反代

终端的 `location` 必须匹配相应路径，而不是落入设置 `Connection ""` 的 `location /` 或 `location /api/`。`Connection ""` 会剥掉 `Upgrade`，Node 收不到握手请求。

只有 Node、没有前门时，`proxy_pass` 指 Node（Compose 默认 `:8787`）：

```nginx
location ~ ^/api/panel/((cluster/nodes|vms)/[^/]+/shell|gemini/environments/[^/]+/terminal/ws)$ {
    proxy_pass http://127.0.0.1:8787;
    proxy_http_version 1.1;
    proxy_set_header Host $host;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_buffering off;
    proxy_read_timeout 3600s;
    proxy_send_timeout 3600s;
}
```

网关前门（如 `kin-gateway`）在 `:8787`、托管 Node 在 `:8788` 时，前门不转发控制面内部升级链路，shell 必须直连 Node `:8788`，不要指 `:8787`：

```nginx
location ~ ^/api/panel/((cluster/nodes|vms)/[^/]+/shell|gemini/environments/[^/]+/terminal/ws)$ {
    proxy_pass http://127.0.0.1:8788;
    proxy_http_version 1.1;
    proxy_set_header Host $host;
    proxy_set_header Upgrade $http_upgrade;
    proxy_set_header Connection "upgrade";
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_set_header X-Forwarded-Proto $scheme;
    proxy_buffering off;
    proxy_read_timeout 3600s;
    proxy_send_timeout 3600s;
}
```

改完 `nginx -t`，然后 `systemctl reload nginx`。不要为此重启 `kin-gateway`。

## 握手对不上时看到什么

用面板登录拿到的 ticket 打公网（把 `<id>`、`<ticket>` 换成刚申请的；ticket 打在命令历史里，用完即废）：

```bash
curl -sk -D - -o /dev/null \
  -H "Connection: Upgrade" -H "Upgrade: websocket" \
  -H "Sec-WebSocket-Version: 13" \
  -H "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==" \
  "https://<域名>/api/panel/vms/<id>/shell?ticket=<ticket>"
```

| 状态行 | 含义 |
|---|---|
| `101 Switching Protocols` | nginx 已把 Upgrade 交给 Node |
| `401`，`Connection: keep-alive`，正文 `missing_api_key` | 没进 shell location，落到了普通 `/api/`。网关前门或 Node 把它当成要登录的 HTTP 请求 |
| `401`，且 location 已匹配 | ticket 空、过期或用过。重新申请对应终端的 ticket |
| `502` / `504` | `proxy_pass` 指错端口，或 Node 没在听 |

再确认实际生效的是哪一段：

```bash
nginx -T 2>/dev/null | grep -n shell
```

生产机上这一段的 `proxy_pass` 必须是 `127.0.0.1:8788`。

## 和页面资源分开看

「连不上」和「页面没加载」不是同一件事。

```bash
# 控制台入口。应有 <title>vm2api</title> 和 id="root"
curl -sk -o /dev/null -w '%{http_code}\n' https://<域名>/

# 终端脚本。文件名以线上 index 的引用为准，应 200，Content-Type 含 javascript
grep -o 'assets/ws-terminal[^"]*' /var/www/kin-console/index.html
```

这两个 200，但握手不是 101：只查 nginx location，不用重编 `web/dist`，也不用重启 Node。

## 静态资源与 JSON 响应压缩（gzip / brotli）

管理台静态资源与较大的 JSON API 响应建议在 nginx 层开启压缩；**不要**将 `text/event-stream` 加入压缩类型，也不要改动上方终端 WebSocket 的 `Upgrade` / `proxy_buffering off` 规则。

```nginx
# 放在 server {} 或 http {} 中（仅压缩 >= 1KB 的静态资源与 JSON/文本）
gzip on;
gzip_vary on;
gzip_proxied any;
gzip_comp_level 5;
gzip_min_length 1024;
gzip_types
    application/json
    application/javascript
    text/css
    text/plain
    text/xml
    application/xml
    image/svg+xml
    application/wasm;

# 可选：若 nginx 已编译加载 ngx_brotli 模块，取消注释启用 Brotli
# brotli on;
# brotli_comp_level 5;
# brotli_min_length 1024;
# brotli_types
#     application/json
#     application/javascript
#     text/css
#     text/plain
#     text/xml
#     application/xml
#     image/svg+xml
#     application/wasm;
```

对 SSE 流式接口（推理 `/v1/`、面板实时流等）显式关闭缓冲与压缩，避免事件攒批延迟；同时保留独立匹配的终端 WebSocket `location`（避免被 `Connection ""` 剥掉 `Upgrade`）：

```nginx
location ~ ^/(v1/|api/panel/.*/stream$) {
    proxy_pass http://127.0.0.1:8787;
    proxy_http_version 1.1;
    proxy_set_header Host $host;
    proxy_set_header Connection "";
    proxy_buffering off;
    proxy_cache off;
    gzip off;
    # brotli off;  # 启用 ngx_brotli 时一并关闭
    proxy_read_timeout 600s;
}
```

改完执行 `nginx -t && systemctl reload nginx`。
