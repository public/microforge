# ci-vm: a VM for CI jobs that need a whole machine

wicket's Docker/gVisor suites (wk-867) start containers under runsc, install wicket system-wide and
call `sudo`: they can't run in a box, and on home1 itself a branch would be root there. They run in
**ci-vm**, a KVM VM on home1, driven by **`mf runner`** (mf-chb.9) from home1 over ssh. mf's
`[ci.profile.wicket-host]` (deploy/wicket/program/mf.toml) sends them there: the wicket repo's
`e2e` workflow, on main only (Alex, 2026-12-02), never a branch.

- **The VM:** Ubuntu 24.04, 8 GB, 4 vCPU, a 60 GB disk; a user `ci` with passwordless sudo; Docker
  with runsc registered; Rust. It runs as the unprivileged user `ci-vm` (`ci-vm.service`).
  A full suite run peaked at about 3.2 GB.
- **Its network:** QEMU starts passt with `--no-map-gw`: the guest reaches the internet (crates,
  images) and the LAN like any other device, but not home1's loopback services (the Beads web UI,
  wicket's console). ssh in on 127.0.0.1:2223 only.
- **Nightly reset:** at 03:30 (`ci-vm-reset.timer`) its disk goes back to `golden.qcow2`, the
  provisioned image, so nothing a job leaves lasts past a night. It waits for the VM to be idle
  (up to 6 h) rather than cut a job off, and leaves it stopped; `/run/ci-vm.lock` keeps the runner
  from starting it mid-reset. A job running at 03:30 is cut off
  and fails; its next run on main runs it again.
- **On demand (mf-myo.3):** the VM holds 8 GB of home1 while it runs, and boots in about 10 s, so
  it runs only for jobs. The runner starts it (`--start-cmd`, then waits for ssh) when it takes a
  job and the VM is down, and stops it (`--stop-cmd`) once no job came for 15 min (`--idle-stop
  900`). `ci-vm.service` isn't started at boot.
- **The runner:** `mf-runner-wicket-host.service`, a user service of the agent user on home1, with a
  runner token (an agent token named `runner.wicket-host`, `--repos wicket`). Per job it clones the
  commit on home1 (ci-vm never holds a token), ships it over ssh, runs it, streams its log to mf,
  sends `$MF_OUT`, reports its exit, then removes the job's directory and every container.
  One runner process per profile token (mf-g9fu): never run a second on `runner.wicket-host`.

## Set it up on a host

As root (the units and the script are in this directory):

    apt-get install -y passt cloud-image-utils qemu-system-x86 qemu-utils
    useradd --system --home-dir /var/lib/ci-vm --create-home --shell /usr/sbin/nologin -G kvm ci-vm
    # Ubuntu's passt AppArmor profile allows its socket only under /tmp or libvirt's paths;
    # QEMU starting passt itself (-netdev passt) avoids the socket path altogether.

Then, with the runner's key (`ssh-keygen -t ed25519 -N '' -f ~agent/.ssh/ci-vm_ed25519`):

    cd /var/lib/ci-vm
    curl -fLO https://cloud-images.ubuntu.com/noble/current/noble-server-cloudimg-amd64.img   # check SHA256SUMS
    sed "s|@SSH_PUBKEY@|$(cat ~agent/.ssh/ci-vm_ed25519.pub)|" user-data.in > user-data
    printf 'instance-id: ci-vm-1\nlocal-hostname: ci-vm\n' > meta-data
    cloud-localds seed.iso user-data meta-data
    qemu-img create -f qcow2 -F qcow2 -b noble-server-cloudimg-amd64.img disk.qcow2 60G
    chown ci-vm: *
    cp ci-vm.service ci-vm-reset.service ci-vm-reset.timer /etc/systemd/system/
    install -m 0755 ci-vm-reset /usr/local/sbin/
    systemctl daemon-reload && systemctl start ci-vm.service
    # The runner starts and stops it (mf-myo.3): the agent user may run exactly these two.
    printf 'agent ALL=(root) NOPASSWD: /usr/bin/flock /run/ci-vm.lock systemctl start ci-vm, /usr/bin/systemctl stop ci-vm\n' > /etc/sudoers.d/ci-vm

Wait for `/var/lib/ci-vm-ready` in the guest, check `sudo docker run --rm --runtime=runsc
hello-world` there, then save the golden image and turn the nightly reset on:

    systemctl stop ci-vm
    runuser -u ci-vm -- qemu-img convert -O qcow2 disk.qcow2 golden.qcow2
    /usr/local/sbin/ci-vm-reset
    systemctl enable --now ci-vm-reset.timer

To change what the image has, change it in the running VM (or in user-data.in and provision again),
stop the VM, and convert `disk.qcow2` into `golden.qcow2` again. Stop Docker inside first
(`sudo systemctl stop docker docker.socket`) so no container is captured half-way, then
`sudo fstrim -av`: the disk passes discards through (`discard=unmap`), so what a run wrote and
deleted isn't baked in. (The first bake, on 2026-12-02, was 33 GB for 9.6 GB of files before the
free space was zeroed; it is 6.8 GB.)

As the agent user, the runner:

    mf token add --agent runner.wicket-host --repos wicket --expires 365d > ~/.config/microforge/runner-wicket-host-token
    cp mf-runner-wicket-host.service ~/.config/systemd/user/ && systemctl --user enable --now mf-runner-wicket-host
