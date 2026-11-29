#!/usr/bin/env bash
# Install BigScale on a fresh Ubuntu (22.04+) or Debian (12+) server that has a
# public IPv4 address. The panel and the network answer at <ip-with-dashes>.sslip.io
# with automatic HTTPS, so nobody needs to buy a domain. Running it again repairs
# and updates the same install; data in /opt/bigscale stays.
#
#   sudo bash install.sh --ip 203.0.113.5 [--admin ACCOUNT]
#
# A new network starts closed, as BigScale keeps any network once it has
# rules: everyone reaches their own devices and the panel, invites add the
# rest, and ACCOUNT (the one the installing computer joins as) administers it.
#
# BigLace's "Create my network" runs it over SSH and follows its output: one
# "::step ID" line as each stage starts, "::listening PORTS" while it waits to be
# reached from outside, "::error CODE text" before a failing
# exit, and "::done JSON" at the end with the panel address and first password.
set -euo pipefail

series=0.20 # image series: patch releases arrive by themselves, never a new minor
dir=/opt/bigscale
ip=""
admin=""

while (($# >= 2)); do
	case $1 in
	--ip) ip=$2 ;;
	--admin) admin=$2 ;;
	*) break ;;
	esac
	shift 2
done
if (($# > 0)) || [[ -z $ip ]]; then
	printf '::error usage usage: sudo bash install.sh --ip PUBLIC_IPV4 [--admin ACCOUNT]\n'
	exit 2
fi

step() { printf '::step %s\n' "$1"; }
fail() {
	printf '::error %s %s\n' "$1" "$2"
	exit 1
}

step prepare
[[ $EUID -eq 0 ]] || fail not-root "run as root or with sudo"
# shellcheck source=/dev/null
. /etc/os-release
case "$ID:${VERSION_ID%%.*}" in
ubuntu:2[2-9] | ubuntu:[3-9]? | debian:1[2-9]) ;;
*) fail unsupported-os "needs Ubuntu 22.04+ or Debian 12+, found ${PRETTY_NAME:-unknown}" ;;
esac
if [[ ! $ip =~ ^([0-9]{1,3})\.([0-9]{1,3})\.([0-9]{1,3})\.([0-9]{1,3})$ ]]; then
	fail bad-ip "not an IPv4 address: $ip"
fi
for octet in "${BASH_REMATCH[@]:1}"; do
	((octet <= 255)) || fail bad-ip "not an IPv4 address: $ip"
done
case $ip in
10.* | 127.* | 192.168.* | 169.254.* | 172.1[6-9].* | 172.2[0-9].* | 172.3[01].* | 100.6[4-9].* | 100.[7-9][0-9].* | 100.1[01][0-9].* | 100.12[0-7].*)
	fail bad-ip "$ip is a private address; use the server's public IP"
	;;
esac
host="${ip//./-}.sslip.io"
[[ -z $admin || $admin =~ ^[a-z0-9][a-z0-9-]{0,62}$ ]] || fail bad-admin "not an account name: $admin"

export DEBIAN_FRONTEND=noninteractive
apt-get update -q >/dev/null || fail packages "apt-get update failed"
apt-get install -y -q curl ca-certificates sqlite3 python3 >/dev/null || fail packages "could not install curl, sqlite3 and python3"
[[ $(getent ahostsv4 "$host" | awk 'NR == 1 { print $1 }') == "$ip" ]] ||
	fail dns "$host does not resolve to $ip"

step docker
if ! command -v docker >/dev/null; then
	compose_pkg=docker-compose-v2
	[[ $ID == debian ]] && compose_pkg=docker-compose
	apt-get install -y -q docker.io "$compose_pkg" >/dev/null || fail docker "could not install Docker"
fi
systemctl enable --now docker >/dev/null 2>&1 || fail docker "Docker did not start"
if docker compose version >/dev/null 2>&1; then
	compose=(docker compose)
elif command -v docker-compose >/dev/null; then
	compose=(docker-compose)
else
	fail docker "Docker Compose is missing"
fi

step firewall
# ufw guards the server from here on: SSH and BigScale's ports in, nothing
# else. SSH (22, which BigLace uses, and any port sshd is set to) is allowed
# before ufw is enabled, so this session can't lock itself out.
mapfile -t ssh_ports < <({
	echo 22
	sshd -T 2>/dev/null | awk '$1 == "port" { print $2 }'
} | sort -u)
command -v ufw >/dev/null || apt-get install -y -q ufw >/dev/null || fail firewall "could not install ufw"
for port in "${ssh_ports[@]}"; do ufw allow "$port/tcp" >/dev/null; done
for rule in 80/tcp 443/tcp 443/udp 3478/udp; do ufw allow "$rule" >/dev/null; done
ufw default deny incoming >/dev/null
ufw --force enable >/dev/null || fail firewall "could not enable ufw"
# Oracle's images reject everything but SSH in iptables, below any cloud firewall.
if [[ $(iptables -S INPUT 2>/dev/null) == *"-j REJECT"* ]]; then
	for rule in "tcp 80" "tcp 443" "udp 443" "udp 3478"; do
		read -r proto port <<<"$rule"
		iptables -C INPUT -p "$proto" --dport "$port" -j ACCEPT 2>/dev/null ||
			iptables -I INPUT 1 -p "$proto" --dport "$port" -j ACCEPT
	done
	if command -v netfilter-persistent >/dev/null; then netfilter-persistent save >/dev/null 2>&1 || true; fi
fi

step ports
# Something must answer on TCP 80 and 443 for a check from outside: a short-lived
# listener where nothing does yet (Caddy already does on a repeated run).
probes=()
for port in 80 443; do
	if [[ -z $(ss -ltnH "sport = :$port") ]]; then
		timeout 60 python3 -m http.server "$port" --bind 0.0.0.0 >/dev/null 2>&1 &
		probes+=("$!")
	fi
done
sleep 2
printf '::listening 80 443\n'
# BigLace connects from the internet now and stops the install if it can't.
sleep 25
for pid in "${probes[@]}"; do kill "$pid" 2>/dev/null || true; done
wait 2>/dev/null || true

step start
mkdir -p "$dir"
cd "$dir"
printf 'BIGSCALE_DOMAIN=%s\n' "$host" >.env
cat >Caddyfile <<'EOF'
# VPN protocol paths go to the coordinator (8080), the rest to the panel (3000).
{$BIGSCALE_DOMAIN} {
	@engine path /key /machine/* /ts2021 /derp /derp/*
	reverse_proxy @engine bigscale:8080
	reverse_proxy bigscale:3000
}
EOF
cat >docker-compose.yml <<EOF
# Written by BigScale's install.sh; running it again rewrites this file.
services:
  bigscale:
    image: talesam/bigscale:$series
    container_name: bigscale
    restart: unless-stopped
    cap_add: [NET_ADMIN]
    devices: ["/dev/net/tun:/dev/net/tun"]
    environment:
      BIGSCALE_PUBLIC_URL: https://\${BIGSCALE_DOMAIN}
      COOKIE_SECURE: "true"
    volumes:
      - ./config:/etc/bigscale
      - ./data/server:/var/lib/bigscale
      - ./data/panel:/data
      - ./data/tailscale:/var/lib/tailscale
    ports:
      - "3478:3478/udp"
    expose: ["3000", "8080"]
  caddy:
    image: caddy:2
    container_name: bigscale-caddy
    restart: unless-stopped
    environment:
      BIGSCALE_DOMAIN: \${BIGSCALE_DOMAIN}
    ports:
      - "80:80"
      - "443:443"
      - "443:443/udp"
    volumes:
      - ./Caddyfile:/etc/caddy/Caddyfile:ro
      - ./data/caddy:/data
    depends_on: [bigscale]
EOF
"${compose[@]}" pull -q 2>/dev/null || fail start "could not download the BigScale images"
"${compose[@]}" up -d --remove-orphans >/dev/null 2>&1 || fail start "the containers did not start"
# The rules the panel keeps for itself (policy-groups.ts) and the first
# administrator, written only where no policy exists yet: a repeated run
# leaves the network's rules as they are.
policy=""
for _ in $(seq 30); do
	if policy=$(docker exec bigscale headscale policy get 2>&1); then
		break
	elif [[ $policy == *"not found"* ]]; then
		policy=""
		break
	fi
	policy=unanswered
	sleep 2
done
[[ $policy != unanswered ]] || fail start "the BigScale engine did not answer"
if [[ -z $policy ]]; then
	groups="{}"
	[[ -z $admin ]] || groups="{\"group:admins\":[\"$admin@\"]}"
	cat >config/initial-policy.json <<EOF
{"groups":$groups,"acls":[
{"action":"accept","src":["*"],"dst":["_panel@:3000"]},
{"action":"accept","src":["_panel@"],"dst":["*:41980"]},
{"action":"accept","src":["autogroup:member"],"dst":["autogroup:self:*"]}]}
EOF
	docker exec bigscale headscale policy set -f /etc/bigscale/initial-policy.json >/dev/null 2>&1 ||
		fail start "could not write the network's first rules"
	rm -f config/initial-policy.json
fi

step certificate
# Asked locally, but only a certificate for $host passes: Let's Encrypt issues
# it after reaching this server from the internet on TCP 80.
https_ok() { curl -fs -o /dev/null --max-time 5 --resolve "$host:443:127.0.0.1" "https://$host/login"; }
for _ in $(seq 60); do
	https_ok && break
	sleep 5
done
https_ok || fail certificate "no certificate for $host: are TCP 80 and 443 open in the provider's firewall?"

step maintenance
compose_cmd="${compose[*]}"
cat >/etc/systemd/system/bigscale-update.service <<EOF
[Unit]
Description=Update BigScale within its release series
After=docker.service
[Service]
Type=oneshot
WorkingDirectory=$dir
ExecStart=/usr/bin/env $compose_cmd pull -q
ExecStart=/usr/bin/env $compose_cmd up -d
EOF
cat >/etc/systemd/system/bigscale-update.timer <<'EOF'
[Unit]
Description=Update BigScale every week
[Timer]
OnCalendar=Sun 04:00
RandomizedDelaySec=2h
Persistent=true
[Install]
WantedBy=timers.target
EOF
cat >/etc/systemd/system/bigscale-backup.service <<EOF
[Unit]
Description=Back up BigScale's database and panel data
[Service]
Type=oneshot
WorkingDirectory=$dir
# Percent and dollar signs are doubled for systemd, which passes single ones to sh.
ExecStart=/bin/sh -c 'install -d -m 700 backups && d=\$\$(date +%%Y%%m%%d) && sqlite3 data/server/db.sqlite ".backup backups/db-\$\$d.sqlite" && tar czf backups/panel-\$\$d.tar.gz data/panel config && find backups -type f -mtime +7 -delete'
EOF
cat >/etc/systemd/system/bigscale-backup.timer <<'EOF'
[Unit]
Description=Back up BigScale every day
[Timer]
OnCalendar=daily
RandomizedDelaySec=1h
Persistent=true
[Install]
WantedBy=timers.target
EOF
systemctl daemon-reload
systemctl enable --now bigscale-update.timer bigscale-backup.timer >/dev/null 2>&1

password=""
pw_file=data/panel/initial-admin-password
[[ -s $pw_file ]] && password=$(<"$pw_file")
rm -f "$pw_file"
# The first password is letters and digits only, so it needs no JSON escaping;
# an install that already had an admin reports none.
printf '::done {"panel_url":"https://%s","admin_user":"admin","admin_password":"%s"}\n' "$host" "$password"
