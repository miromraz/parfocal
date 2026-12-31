# Stage a build made with cargo build --release -p parfocal-daemon.
SESSION_DBUS ?= 0
BINDIR ?= ../target/release
usr = $(DESTDIR)/usr

.PHONY: install
install:
	install -Dm755 -t $(usr)/bin $(BINDIR)/parfocald $(BINDIR)/parfocal-ctl
	install -Dm644 -t $(usr)/share/parfocal/platforms ../data/platforms/*.toml
	install -Dm644 -t $(usr)/share/parfocal/tuning ../data/tuning/*.toml
	install -Dm644 -t $(usr)/lib/systemd/user user/parfocald.service
	install -Dm644 -t $(usr)/lib/systemd/system system/parfocald.service
	install -Dm644 -t $(usr)/lib/udev/rules.d 72-parfocal.rules 91-parfocal-torch.rules
	install -Dm644 -t $(usr)/lib/sysusers.d parfocal.conf
	install -Dm644 -t $(usr)/share/wireplumber/scripts wireplumber/parfocal.lua
	install -Dm644 -t $(usr)/share/wireplumber/wireplumber.conf.d wireplumber/parfocal.conf
ifeq ($(SESSION_DBUS),1)
	install -Dm644 -t $(usr)/share/dbus-1/services local.parfocal.Parfocal1.service
endif
