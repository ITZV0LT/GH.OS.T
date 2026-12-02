#!/bin/sh
# GH.OS.T Wi-Fi simulator: virtual access points for testing Wi-Fi without hardware.
# Run inside WSL/Linux as root:   sh tools/wifisim/sim.sh start [open|wpa2|wpa3|mixed|eap]
#                                 sh tools/wifisim/sim.sh selftest | status | stop
# Then boot GH.OS.T with:          tools\run.ps1 -WifiSim
#
# Radios: wlan0 = access point (hostapd), wlan1 = reference client (selftest),
# GH.OS.T = one more radio attached through bridge.py on tcp port 5555.
# The access point's network is 192.168.77.0/24 with DHCP, NAT'ed to the internet.
set -e
DIR=$(cd "$(dirname "$0")" && pwd)
RUN=/run/ghost-wifisim
mkdir -p $RUN

stop() {
    for p in bridge hostapd wpas dnsmasq; do
        [ -f $RUN/$p.pid ] && kill "$(cat $RUN/$p.pid)" 2>/dev/null || true
        rm -f $RUN/$p.pid
    done
    sleep 0.5
}

ap_conf() {
    mode=$1
    cat <<EOF
interface=wlan0
driver=nl80211
hw_mode=g
channel=6
country_code=US
ieee80211n=1
ctrl_interface=$RUN/hostapd
EOF
    case $mode in
        open) echo "ssid=GhostNet-Open" ;;
        wpa2) printf 'ssid=GhostNet-WPA2\nwpa=2\nwpa_key_mgmt=WPA-PSK\nrsn_pairwise=CCMP\nwpa_passphrase=spectral123\n' ;;
        wpa3) printf 'ssid=GhostNet-WPA3\nwpa=2\nwpa_key_mgmt=SAE\nrsn_pairwise=CCMP\nieee80211w=2\nsae_password=spectral123\nsae_pwe=2\n' ;;
        mixed) printf 'ssid=GhostNet-Mixed\nwpa=2\nwpa_key_mgmt=WPA-PSK SAE\nrsn_pairwise=CCMP\nieee80211w=1\nwpa_passphrase=spectral123\nsae_password=spectral123\nsae_pwe=2\n' ;;
        eap) printf 'ssid=GhostNet-Enterprise\nwpa=2\nwpa_key_mgmt=WPA-EAP\nrsn_pairwise=CCMP\nieee8021x=1\neap_server=1\neap_user_file=%s/eap_users\nca_cert=%s/certs/ca.pem\nserver_cert=%s/certs/server.pem\nprivate_key=%s/certs/server.key\n' $RUN $RUN $RUN $RUN ;;
    esac
}

eap_setup() {
    mkdir -p $RUN/certs
    cd $RUN/certs
    if [ ! -f server.pem ]; then
        openssl req -x509 -newkey rsa:2048 -nodes -keyout ca.key -out ca.pem -days 3650 -subj "/CN=GhostNet Test CA" 2>/dev/null
        openssl req -newkey rsa:2048 -nodes -keyout server.key -out server.csr -subj "/CN=radius.ghostnet.test" 2>/dev/null
        openssl x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial -out server.pem -days 3650 2>/dev/null
    fi
    cd - >/dev/null
    cat > $RUN/eap_users <<'EOF'
* PEAP,TTLS,TLS
"ghost" MSCHAPV2,PAP "spectral123" [2]
EOF
}

start() {
    mode=${1:-wpa2}
    stop
    modprobe mac80211_hwsim radios=2 2>/dev/null || true
    [ -e /sys/class/net/wlan0 ] || { echo "no hwsim radios"; exit 1; }
    setsid python3 "$DIR/bridge.py" > $RUN/bridge.log 2>&1 < /dev/null &
    echo $! > $RUN/bridge.pid
    sleep 1
    [ "$mode" = eap ] && eap_setup
    ap_conf "$mode" > $RUN/hostapd.conf
    ip link set wlan0 down 2>/dev/null || true
    hostapd -B -P $RUN/hostapd.pid -f $RUN/hostapd.log $RUN/hostapd.conf
    ip addr flush dev wlan0
    ip addr add 192.168.77.1/24 dev wlan0
    dnsmasq --listen-address=192.168.77.1 --bind-interfaces --dhcp-range=192.168.77.50,192.168.77.150,12h \
        --pid-file=$RUN/dnsmasq.pid --log-facility=$RUN/dnsmasq.log --log-dhcp
    sysctl -qw net.ipv4.ip_forward=1
    up=$(ip route | awk '/default/ {print $5; exit}')
    iptables -t nat -C POSTROUTING -s 192.168.77.0/24 -o "$up" -j MASQUERADE 2>/dev/null \
        || iptables -t nat -A POSTROUTING -s 192.168.77.0/24 -o "$up" -j MASQUERADE 2>/dev/null || true
    # Docker (if installed) sets the FORWARD policy to DROP: let the simulated network through.
    iptables -C FORWARD -i wlan0 -j ACCEPT 2>/dev/null || iptables -I FORWARD 1 -i wlan0 -j ACCEPT 2>/dev/null || true
    iptables -C FORWARD -o wlan0 -j ACCEPT 2>/dev/null || iptables -I FORWARD 1 -o wlan0 -j ACCEPT 2>/dev/null || true
    # Docker (if installed) sets the FORWARD policy to DROP: let the simulated network through.
    iptables -C FORWARD -i wlan0 -j ACCEPT 2>/dev/null || iptables -I FORWARD 1 -i wlan0 -j ACCEPT 2>/dev/null || true
    iptables -C FORWARD -o wlan0 -j ACCEPT 2>/dev/null || iptables -I FORWARD 1 -o wlan0 -j ACCEPT 2>/dev/null || true
    # Docker (if installed) sets the FORWARD policy to DROP: let the simulated network through.
    iptables -C FORWARD -i wlan0 -j ACCEPT 2>/dev/null || iptables -I FORWARD 1 -i wlan0 -j ACCEPT 2>/dev/null || true
    iptables -C FORWARD -o wlan0 -j ACCEPT 2>/dev/null || iptables -I FORWARD 1 -o wlan0 -j ACCEPT 2>/dev/null || true
    echo "access point up: $(grep ^ssid $RUN/hostapd.conf) (password spectral123) on channel 6"
}

selftest() {
    # Connect wlan1 with wpa_supplicant to prove the access point and bridge work.
    ssid=$(sed -n 's/^ssid=//p' $RUN/hostapd.conf)
    case $(sed -n 's/^wpa_key_mgmt=//p' $RUN/hostapd.conf) in
        "") net="key_mgmt=NONE" ;;
        SAE) net="key_mgmt=SAE
 sae_password=\"spectral123\"
 ieee80211w=2" ;;
        WPA-EAP) net="key_mgmt=WPA-EAP
 eap=PEAP
 identity=\"ghost\"
 password=\"spectral123\"
 phase2=\"auth=MSCHAPV2\"" ;;
        *) net="psk=\"spectral123\"" ;;
    esac
    printf 'ctrl_interface=%s/wpas\nnetwork={\n ssid="%s"\n %s\n}\n' $RUN "$ssid" "$net" > $RUN/wpas.conf
    ip link set wlan1 up
    wpa_supplicant -B -P $RUN/wpas.pid -i wlan1 -c $RUN/wpas.conf -f $RUN/wpas.log
    for i in $(seq 1 25); do
        sleep 1
        if grep -q "CTRL-EVENT-CONNECTED" $RUN/wpas.log; then
            echo "selftest: reference client connected to $ssid"
            kill "$(cat $RUN/wpas.pid)"; rm -f $RUN/wpas.pid
            return 0
        fi
    done
    echo "selftest: FAILED"; tail -5 $RUN/wpas.log
    kill "$(cat $RUN/wpas.pid)" 2>/dev/null; rm -f $RUN/wpas.pid
    return 1
}

case "$1" in
    start) start "$2" ;;
    stop) stop; echo stopped ;;
    selftest) selftest ;;
    status) tail -5 $RUN/bridge.log; tail -5 $RUN/hostapd.log ;;
    *) echo "usage: sim.sh start [open|wpa2|wpa3|mixed|eap] | selftest | status | stop" ;;
esac
