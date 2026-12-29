#!/bin/bash
set -euo pipefail
source_bin=$(realpath "${1:-target/debug/examples/pipewire_test_source}")
if [[ ${2:-} != private ]];then
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    export XDG_RUNTIME_DIR="$work" HOME="$work" XDG_CONFIG_HOME="$work/config" XDG_STATE_HOME="$work/state" XDG_CACHE_HOME="$work/cache"
    export PIPEWIRE_RUNTIME_DIR="$work" PIPEWIRE_REMOTE=pipewire-0
    unset DBUS_SESSION_BUS_ADDRESS DISPLAY WAYLAND_DISPLAY
    dbus-run-session -- bash "$0" "$source_bin" private
    exit
fi
cd "$XDG_RUNTIME_DIR"
export GIO_USE_VFS=local LC_ALL=C WIREPLUMBER_CONFIG_DIR=$PWD/wp
mkdir wp
cp /usr/share/wireplumber/wireplumber.conf wp/
cleanup(){
    status=$?
    if ((status)); then tail -n 4 *.log; cat source.log; fi
    kill $(jobs -pr) 2>/dev/null || true
    wait || true
}
trap cleanup EXIT
server(){
    pipewire -c /usr/share/pipewire/pipewire.conf >>pw.log 2>&1 &
    server_pid=$!
    sleep .25
    wireplumber -p policy >>wp.log 2>&1 &
    policy_pid=$!
    sleep .3
}
server
"$source_bin" >source.log 2>&1 &
sleep .4
capture(){
    GST_DEBUG_NO_COLOR=1 GST_DEBUG=pipewirepool:5 timeout 9 gst-launch-1.0 -v pipewiresrc target-object=opencam.test num-buffers="$2" ! "$3,width=128,height=64,framerate=30/1" ! identity silent=false sleep-time="${4:-0}" ! filesink buffer-mode=unbuffered location="$1.bin" sync=false >"$1.log" 2>&1
}
wait_frame(){
    for _ in {1..250}; do
        if grep -q 'chain ' "$1.log" 2>/dev/null; then return; fi
        sleep .02
    done
    return 1
}
# Remove just the idle node. It must come back on the same server.
node(){
    pw-dump | python3 -c '
import json, sys
for obj in json.load(sys.stdin):
    if obj["type"] == "PipeWire:Interface:Node" and obj["info"]["props"].get("node.name") == "opencam.test":
        print(obj["id"], obj["info"]["props"]["object.serial"])
'
}
read -r id serial < <(node)
pw-cli destroy "$id"
for _ in {1..100}; do
    if read -r _ replacement < <(node) && [[ $replacement != "$serial" ]]; then break; fi
    sleep .02
done
[[ -n $replacement && $replacement != "$serial" ]] || { echo "idle node was not replaced"; exit 1; }
pw-dump >nodes.json
capture a 37 video/x-raw,format=NV12 &
a=$!
wait_frame a
capture b 8 video/x-raw,format=NV12 65000
wait "$a"
sleep .4
capture c 5 video/x-raw,format=YUY2
sleep .4
if [[ -n ${UDMABUF:-} ]]; then
    capture dma 12 "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=NV12"
    sleep .4
fi
# Kill a consumer holding a frame while a second one keeps streaming.
capture live 30 video/x-raw,format=BGRA &
live=$!
wait_frame live
sleep .2
gst-launch-1.0 -v pipewiresrc target-object=opencam.test ! video/x-raw,format=BGRA ! identity silent=false sleep-time=5000000 ! fakesink >dead.log 2>&1 &
dead=$!
wait_frame dead
sleep .35
kill -KILL "$dead"
wait "$dead" 2>/dev/null || true
wait "$live"
sleep .4
# Inject a requeue failure. The old node must disappear before we connect again.
disconnect=()
if gst-inspect-1.0 pipewiresrc | grep -E '^[[:space:]]+on-disconnect[[:space:]]*:' >/dev/null; then
    disconnect=(on-disconnect=error)
fi
timeout 9 gst-launch-1.0 -v pipewiresrc target-object=opencam.test "${disconnect[@]}" \
    ! video/x-raw,format=YUY2 ! identity silent=false ! fakesink >fault.log 2>&1 &
fault=$!
wait_frame fault
touch fail-next
for _ in {1..100}; do
    if grep -q 'test capture error' source.log; then break; fi
    sleep .02
done
grep -q 'test capture error' source.log
rm fail-next
if (( ${#disconnect[@]} )); then
    rc=0
    wait "$fault" || rc=$?
    [[ $rc == 1 ]]
    grep -q 'ERROR' fault.log
else
    kill "$fault" 2>/dev/null || true
    wait "$fault" || true
fi
sleep .3
pw-dump >recovered.json
capture recovered 6 video/x-raw,format=YUY2
sleep .4
kill "$server_pid"
wait "$server_pid" "$policy_pid" || true
server
sleep 1
capture restart 9 video/x-raw,format=BGRx
sleep .4
python3 - <<'PY'
from pathlib import Path
import re, json
nodes = [obj["info"]["props"] for obj in json.load(open("nodes.json"))
         if obj["type"]=="PipeWire:Interface:Node" and obj["info"]["props"].get("node.name")=="opencam.test"]
assert len(nodes)==1
replaced = [obj["info"]["props"] for obj in json.load(open("recovered.json"))
            if obj["type"]=="PipeWire:Interface:Node" and obj["info"]["props"].get("node.name")=="opencam.test"]
assert len(replaced)==1 and replaced[0]["object.serial"] != nodes[0]["object.serial"]
for key, value in {"media.role":"Camera","media.class":"Video/Source","node.description":"OpenCam Test",
                   "api.libcamera.location":"front","api.libcamera.rotation":"90"}.items():
    assert str(nodes[0][key]) == value, (key, nodes[0])

def verify(name, count, size):
    log = Path(name+'.log').read_text()
    transport = "DmaBuf" if name == "dma" else "MemFd"
    assert "wrap data (" + transport in log and "rotate-270" in log, name
    raw = Path(name+'.bin').read_bytes()
    frames = re.findall(r'chain .*?pts: (\d+:\d+:\d+\.\d+).*?offset: (\d+),', log)
    assert len(frames) == count and len(raw) == count*size, (name,len(frames), len(raw))
    last, previous = '', -1
    seqs = set()
    for i, (pts, seq) in enumerate(frames):
        seq = int(seq)
        assert pts > last and seq > previous, (name, pts, last, seq, previous)
        frame = raw[i*size:(i+1)*size]
        assert frame[:8192] == bytes([seq % 256])*8192, (name, i, seq, frame[0])
        assert frame[8192:] == bytes([123 if size==12288 else 0])*(size-8192), (name, i)
        seqs.add(seq)
        last, previous = pts, seq
    print(name, count, "frames", min(seqs), "through", max(seqs))
    return seqs
a = verify("a",37,12288)
b = verify("b",8,12288)
assert min(a) > 4, "published the stale startup frames"
assert len(a & b) >= 3 and max(a)>max(b)
verify("c",5,16384)
expected = ["NV12","YUYV"]
if Path("dma.log").exists():
    verify("dma",12,12288)
    expected += ["NV12"]
verify("live",30,32768)
verify("recovered",6,16384)
verify("restart",9,32768)
expected += ["AR24","AR24","YUYV","YUYV","XR24"]
log = Path("source.log").read_text()
print(log)
assert re.findall(r'START (\w+)',log) == expected
assert re.findall(r"dispatch: (.*)", log) == ["test: not connected", "test: test capture error", "connection reset"]
assert re.findall(r"FAILED (.*)", log) == ["test"]
stops = re.findall(r'STOP (\d+) (\d+) (\d+)',log)
assert len(stops) == len(expected)
for sent, released, retired in stops:
    assert int(sent) == int(released)+int(retired) and int(retired) <= 8
assert any(retired == "8" for _, _, retired in stops)
assert sum(int(released) for _, released, _ in stops) > 60
PY
