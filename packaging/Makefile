# Stage a build made with cargo build --release -p opencam-daemon.
BINDIR ?= ../target/release
usr = $(DESTDIR)/usr

.PHONY: install
install:
	install -Dm755 -t $(usr)/bin $(BINDIR)/opencamd $(BINDIR)/opencam-ctl
	install -Dm644 -t $(usr)/share/opencam/platforms ../data/platforms/*.toml
	install -Dm644 -t $(usr)/share/opencam/tuning ../data/tuning/*.toml
	install -Dm644 -t $(usr)/lib/systemd/user user/opencamd.service
	install -Dm644 -t $(usr)/lib/systemd/system system/opencamd.service
	install -Dm644 -t $(usr)/lib/udev/rules.d 72-opencam.rules
	install -Dm644 -t $(usr)/lib/sysusers.d opencam.conf
	install -Dm644 -t $(usr)/share/dbus-1/services local.opencam.OpenCam1.service
