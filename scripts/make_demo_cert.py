# -*- coding: utf-8 -*-
"""生成管理端网关的演示用自签 TLS 证书（工单 #3）：Authelia 要求门户与受保护站点都走 https。

在双端架构里的位置：只服务管理端网关（deploy/gateway）。docker-compose 的 gateway-cert 服务在启动时运行本脚本，
证书写进 gateway-certs 卷；已存在就不重新生成（浏览器里信任过一次即可一直用）。
证书覆盖两个演示域名（admin / auth.equip-demo.example.com，保留的 example.com 下的占位名），有效期 2 年。
正式部署请换成厂内 CA 签发的证书，不要用本脚本。

用法：python scripts/make_demo_cert.py <输出目录>
"""
import datetime
import os
import sys

from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.x509.oid import NameOID

DEMO_HOSTNAMES = ("admin.equip-demo.example.com", "auth.equip-demo.example.com")
VALID_DAYS = 730


def main(argv):
    target = argv[0] if argv else "."
    certificate_path, key_path = os.path.join(target, "gateway.crt"), os.path.join(target, "gateway.key")
    if os.path.exists(certificate_path) and os.path.exists(key_path):
        print("演示证书已存在，不重新生成")
        return 0
    os.makedirs(target, exist_ok=True)
    key = ec.generate_private_key(ec.SECP256R1())
    name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, DEMO_HOSTNAMES[0]),
                      x509.NameAttribute(NameOID.ORGANIZATION_NAME, "设备点检原型（演示自签）")])
    now = datetime.datetime.now(datetime.timezone.utc)
    certificate = (x509.CertificateBuilder().subject_name(name).issuer_name(name).public_key(key.public_key())
                   .serial_number(x509.random_serial_number())
                   .not_valid_before(now - datetime.timedelta(minutes=5))
                   .not_valid_after(now + datetime.timedelta(days=VALID_DAYS))
                   .add_extension(x509.SubjectAlternativeName([x509.DNSName(h) for h in DEMO_HOSTNAMES]), critical=False)
                   .sign(key, hashes.SHA256()))
    with open(key_path, "wb") as handle:
        handle.write(key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8,
                                       serialization.NoEncryption()))
    os.chmod(key_path, 0o644)  # nginx 工作进程要能读；卷只挂给网关容器
    with open(certificate_path, "wb") as handle:
        handle.write(certificate.public_bytes(serialization.Encoding.PEM))
    print(f"已生成演示证书：{', '.join(DEMO_HOSTNAMES)}")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
