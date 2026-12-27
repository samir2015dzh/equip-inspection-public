"""本机开发用的小网关（工单 #89 ④）：顶替 Authelia + nginx，给主系统带上身份头。由 run_local.sh 起。

只监听 127.0.0.1，不验证密码：在 /__user 点一下就换成那个演示账号。正式环境的网关见 deploy/gateway 与 deploy/authelia。
用法：python3 scripts/local_gateway.py <对外端口> <主系统端口>；AUTH_GATEWAY_SECRET 与主系统相同。
"""
import http.client
import os
import sys
from http.cookies import SimpleCookie
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse

# 种子数据里的演示账号（main seed，SEED_DEMO_IDENTITIES=1）
USERS = {"it_admin": "系统管理员", "dept_lead": "设备部门", "staff_jj": "设备员（精密加工）", "staff_zp": "设备员（重型装配）"}
COOKIE = "ei_local_user"
# 身份只由本网关给：浏览器自己带来的同名头一律丢掉；逐跳头不转发
DROPPED = {"remote-user", "remote-name", "remote-groups", "remote-email", "x-auth-gateway-secret", "connection", "host", "transfer-encoding"}


class Gateway(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    main_port = 0

    def user(self):
        morsel = SimpleCookie(self.headers.get("Cookie", "")).get(COOKIE)
        return morsel.value if morsel and morsel.value in USERS else "it_admin"

    def answer(self, status, body=b"", headers=()):
        self.send_response(status)
        for key, value in headers:
            self.send_header(key, value)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(body)

    def switch(self):
        wanted = parse_qs(urlparse(self.path).query).get("as", [""])[0]
        if wanted in USERS:
            return self.answer(303, headers=[("Location", "/"), ("Set-Cookie", f"{COOKIE}={wanted}; Path=/; HttpOnly; SameSite=Lax")])
        links = "".join(f'<p><a href="/__user?as={name}">{title}（{name}）</a></p>' for name, title in USERS.items())
        page = f'<!doctype html><meta charset="utf-8"><title>换账号</title><h1>换账号（只供本机开发）</h1><p>现在是 {self.user()}</p>{links}'
        return self.answer(200, page.encode(), [("Content-Type", "text/html; charset=utf-8")])

    def forward(self):
        if urlparse(self.path).path == "/__user":
            return self.switch()
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0)) or None
        headers = {key: value for key, value in self.headers.items() if key.lower() not in DROPPED}
        headers.update({"Host": self.headers.get("Host", ""), "Remote-User": self.user(), "X-Auth-Gateway-Secret": os.environ["AUTH_GATEWAY_SECRET"]})
        upstream = http.client.HTTPConnection("127.0.0.1", self.main_port, timeout=120)
        try:
            upstream.request(self.command, self.path, body=body, headers=headers)
            reply = upstream.getresponse()
            data = reply.read()
        except OSError as error:
            return self.answer(502, f"主系统没应答：{error}".encode(), [("Content-Type", "text/plain; charset=utf-8")])
        finally:
            upstream.close()
        kept = [(key, value) for key, value in reply.getheaders() if key.lower() not in {"content-length", "connection", "transfer-encoding"}]
        return self.answer(reply.status, data, kept)

    do_GET = do_POST = do_HEAD = forward


if __name__ == "__main__":
    port, Gateway.main_port = int(sys.argv[1]), int(sys.argv[2])
    ThreadingHTTPServer(("127.0.0.1", port), Gateway).serve_forever()
