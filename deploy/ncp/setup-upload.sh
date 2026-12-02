#!/usr/bin/env bash
set -euo pipefail

if (( EUID != 0 )) || (( $# != 1 )) || [[ ! "$1" =~ ^[A-Za-z0-9][A-Za-z0-9.-]*$ ]]; then
    echo "Usage: sudo bash $0 PUBLIC_IP_OR_HOSTNAME" >&2
    exit 2
fi

public_host=$1
umask 022
downloads=$(mktemp -d)
trap 'rm -rf -- "$downloads"' EXIT

curl -fsSL --retry 3 -o "$downloads/weed.tar.gz" \
    https://github.com/seaweedfs/seaweedfs/releases/download/4.56/linux_amd64.tar.gz
curl -fsSL --retry 3 -o "$downloads/caddy.tar.gz" \
    https://github.com/caddyserver/caddy/releases/download/v2.11.9/caddy_2.11.9_linux_amd64.tar.gz
(
    cd "$downloads"
    sha256sum -c <<'EOF'
a8e88eddf8d3d11bcc1ed9da13f005a62f30d2c960d0f33e1ad1c34642223a77  weed.tar.gz
5b8cb7faf8726a2028ad96a66e54e6e81e8f361bc6175e5d22bbd997cc5177fb  caddy.tar.gz
EOF
    tar -xzf weed.tar.gz weed
    tar -xzf caddy.tar.gz caddy
)

install -d /opt/walnut-upload/bin /etc/walnut-upload
install -m 0755 "$downloads/weed" "$downloads/caddy" /opt/walnut-upload/bin/
for account in walnut-upload walnut-web; do
    if ! id -u "$account" >/dev/null 2>&1; then
        useradd --system --user-group --no-create-home --shell /usr/sbin/nologin "$account"
    fi
done

if [[ ! -e /etc/walnut-upload/s3.json ]]; then
    umask 077
    python3 - "$downloads/s3.json" <<'PY'
import json
import secrets
import sys

bucket = "walnut-recordings"
identity = {
    "name": "recorder",
    "credentials": [{"accessKey": secrets.token_hex(12), "secretKey": secrets.token_hex(32)}],
    "actions": [f"Write:{bucket}"],
}
with open(sys.argv[1], "w") as config:
    json.dump({"identities": [identity]}, config)
PY
    install -o root -g walnut-upload -m 0640 "$downloads/s3.json" /etc/walnut-upload/s3.json
    umask 022
fi

cat > /etc/systemd/system/walnut-upload-storage.service <<'EOF'
[Unit]
Description=Walnut Recorder object storage
After=network.target

[Service]
User=walnut-upload
Group=walnut-upload
StateDirectory=walnut-upload
StateDirectoryMode=0700
WorkingDirectory=/var/lib/walnut-upload
Environment=S3_BUCKET=walnut-recordings
ExecStart=/opt/walnut-upload/bin/weed mini -dir=/var/lib/walnut-upload -ip=127.0.0.1 -ip.bind=127.0.0.1 -s3.config=/etc/walnut-upload/s3.json -s3.iam=false -admin.ui=false -webdav=false
Restart=on-failure
NoNewPrivileges=true

[Install]
WantedBy=multi-user.target
EOF

cat > /etc/walnut-upload/Caddyfile <<EOF
{
    admin off
    auto_https disable_redirects
    default_sni $public_host
}

https://$public_host {
    tls {
        issuer acme {
            profile shortlived
            disable_http_challenge
        }
    }

    @session_file path_regexp rec ^/walnut-recordings/session_[0-9]+/(recording_000[.]mkv|events_000[.]mcap|setup[.]json|meta[.]json)$
    handle @session_file {
        @upload {
            method PUT POST
            not header X-Amz-Copy-Source *
        }
        @abort {
            method DELETE
            query uploadId=*
        }
        handle @upload {
            reverse_proxy 127.0.0.1:8333
        }
        handle @abort {
            reverse_proxy 127.0.0.1:8333
        }
        handle {
            respond 405
        }
    }
    handle {
        respond 404
    }
}
EOF

cat > /etc/systemd/system/walnut-upload-https.service <<'EOF'
[Unit]
Description=Walnut Recorder HTTPS uploads
Wants=network-online.target walnut-upload-storage.service
After=network-online.target walnut-upload-storage.service

[Service]
User=walnut-web
Group=walnut-web
StateDirectory=walnut-upload-tls
StateDirectoryMode=0700
Environment=XDG_DATA_HOME=/var/lib/walnut-upload-tls
Environment=XDG_CONFIG_HOME=/var/lib/walnut-upload-tls
ExecStart=/opt/walnut-upload/bin/caddy run --config /etc/walnut-upload/Caddyfile --adapter caddyfile
AmbientCapabilities=CAP_NET_BIND_SERVICE
CapabilityBoundingSet=CAP_NET_BIND_SERVICE
Restart=on-failure
NoNewPrivileges=true

[Install]
WantedBy=multi-user.target
EOF

/opt/walnut-upload/bin/caddy adapt --adapter caddyfile --config /etc/walnut-upload/Caddyfile >/dev/null
systemctl daemon-reload
systemctl enable walnut-upload-storage.service walnut-upload-https.service
systemctl restart walnut-upload-storage.service walnut-upload-https.service
echo "HTTPS endpoint: https://$public_host"
