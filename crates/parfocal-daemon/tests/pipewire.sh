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
    if [[ -n ${paused:-} ]]; then kill -CONT "$paused" 2>/dev/null || true; fi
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
    GST_DEBUG_NO_COLOR=1 GST_DEBUG=pipewirepool:5 timeout 9 gst-launch-1.0 -v pipewiresrc target-object=parfocal.test num-buffers="$2" ! "$3,width=128,height=64,framerate=30/1" ! identity silent=false sleep-time="${4:-0}" ! filesink buffer-mode=unbuffered location="$1.bin" sync=false >"$1.log" 2>&1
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
    if obj["type"] == "PipeWire:Interface:Node" and obj["info"]["props"].get("node.name") == "parfocal.test":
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
# A client sets the brightness (property 6) and starts a focus search (10).
read -r id _ < <(node)
pw-cli set-param "$id" Props '{ 16777222: 1.5, 16777226: 0 }' >/dev/null
sleep .3
pw-dump >state.json
capture a 37 video/x-raw,format=NV12 &
a=$!
wait_frame a
capture b 8 video/x-raw,format=NV12 65000
wait "$a"
sleep .4
capture c 5 video/x-raw,format=YUY2
sleep .4
# Another pool of the same format. Stop the entire reader, including its graph thread,
# across several triggers while a second client keeps consuming the frames.
capture fast 40 video/x-raw,format=YUY2 &
fast=$!
wait_frame fast
GST_DEBUG_NO_COLOR=1 GST_DEBUG=pipewirepool:5 gst-launch-1.0 -v pipewiresrc target-object=parfocal.test num-buffers=12 \
    ! video/x-raw,format=YUY2,width=128,height=64,framerate=30/1 ! identity silent=false sleep-time=43000 \
    ! filesink buffer-mode=unbuffered location=paused.bin sync=false >paused.log 2>&1 &
paused=$!
wait_frame paused
for _ in {1..3}; do
    kill -STOP "$paused"
    sleep .12
    kill -CONT "$paused"
    sleep .06
done
wait "$fast"
timeout 5 tail --pid="$paused" -f /dev/null
wait "$paused"
unset paused
sleep .4
if [[ -n ${UDMABUF:-} ]]; then
    capture dma 12 "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=NV12"
    sleep .4
fi
# A recorder keeps the first frame until its encoder runs. That is no reason to start over.
capture slow 1 video/x-raw,format=YUY2 1500000
sleep .4
# Kill a consumer holding a frame while a second one keeps streaming.
capture live 30 video/x-raw,format=BGRA &
live=$!
wait_frame live
sleep .2
gst-launch-1.0 -v pipewiresrc target-object=parfocal.test ! video/x-raw,format=BGRA ! identity silent=false sleep-time=5000000 ! fakesink >dead.log 2>&1 &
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
timeout 9 gst-launch-1.0 -v pipewiresrc target-object=parfocal.test "${disconnect[@]}" \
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
# One app sets the brightness. The next one locks the exposure (property 2) before it starts.
read -r id _ < <(node)
pw-cli set-param "$id" Props '{ 16777222: 2.0 }' >/dev/null
capture bright 6 video/x-raw,format=YUY2
sleep 2.2
pw-cli set-param "$id" Props '{ 16777218: 1 }' >/dev/null
capture locked 6 video/x-raw,format=YUY2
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
nodes_info = [obj["info"] for obj in json.load(open("nodes.json"))
              if obj["type"]=="PipeWire:Interface:Node" and obj["info"]["props"].get("node.name")=="parfocal.test"]
nodes = [info["props"] for info in nodes_info]
assert len(nodes)==1
replaced = [obj["info"]["props"] for obj in json.load(open("recovered.json"))
            if obj["type"]=="PipeWire:Interface:Node" and obj["info"]["props"].get("node.name")=="parfocal.test"]
assert len(replaced)==1 and replaced[0]["object.serial"] != nodes[0]["object.serial"]
for key, value in {"media.role":"Camera","media.class":"Video/Source","node.description":"Parfocal Test",
                   "api.libcamera.location":"front","api.libcamera.rotation":"90","priority.session":"700",
                   "parfocal.camera":"test","device.devids":"[20736]"}.items():
    assert str(nodes[0][key]) == value, (key, nodes[0])

names = {info["description"]: info for info in nodes_info[0]["params"]["PropInfo"]}
assert {"ScalerCrop", "AfWindows", "AfMode", "ExposureValue"} <= set(names), names
assert str(nodes[0]["api.libcamera.scaler-crop-maximum"]) == "0,0,128,64", nodes[0]
state = [obj["info"]["props"] for obj in json.load(open("state.json"))
         if obj["type"]=="PipeWire:Interface:Node" and obj["info"]["props"].get("node.name")=="parfocal.test"]
assert state[0]["api.libcamera.af-state"] == "focused", state[0]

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
c = verify("c",5,16384)
fast = verify("fast",40,16384)
paused = verify("paused",12,16384)
assert max(c) < min(fast) and len(fast & paused) >= 3
expected = ["NV12","YUYV","YUYV"]
if Path("dma.log").exists():
    verify("dma",12,12288)
    expected += ["NV12"]
verify("slow",1,16384)
expected += ["YUYV"]
verify("live",30,32768)
for name in ["recovered", "bright", "locked"]:
    verify(name,6,16384)
verify("restart",9,32768)
expected += ["AR24","AR24"] + ["YUYV"] * 4 + ["XR24"]
log = Path("source.log").read_text()
print(log)
controls = re.findall(r'CONTROL (.*)', log)
assert "exposure_compensation: 1.5" in controls[0] and controls[0].endswith("true"), controls
bright = next(i for i, c in enumerate(controls) if "exposure_compensation: 2.0" in c)
later = [c for c in controls[:bright] if "exposure_compensation: 1.5" not in c]
assert later and later == controls[bright - len(later):bright], ("the next app got it too", controls)
assert all("exposure_compensation: 0.0" in c for c in later), later
locked = [c for c in controls if "lock_time: true" in c]
assert len(locked) == 2 and "exposure_compensation: 0.0" in locked[1], ("a late setting brought the others back", locked)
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
