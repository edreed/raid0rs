#!/usr/bin/env bash

set -euo pipefail

[ "$(id -u)" -ne 0 ] && exec sudo -E -H env PATH="${PATH}" "$0" "$@"

print_banner() {
    echo "=============================================================================="
    echo "$*"
    echo "=============================================================================="
}

GITROOT="$(git rev-parse --show-toplevel)"
SPDKRPC="${GITROOT}/scripts/spdk_rpc.sh"

LCORES="(0-3)"
CPUMASK="E"

BUILD_PROFILE=debug
BUILD_OPTS=()

UBLK_TARGET=false
NVMF_TARGET=false

while [[ $# -gt 0 ]]; do
    case "$1" in
    --release|-r)
        BUILD_OPTS+=("--release")
        BUILD_PROFILE=release
        shift
        ;;
    --nvmf|n)
        NVMF_TARGET=true
        shift
        ;;
    --ublk|u)
        UBLK_TARGET=true
        shift
        ;;
    *)
        echo "Unknown option: $1"
        exit 1
        ;;
    esac
done

RAID5RS="${GITROOT}/target/${BUILD_PROFILE}/raid0rs"

print_banner 'Building "raid0rs" application'
cargo build

print_banner 'Starting "raid0rs" application'
"$RAID5RS" --lcores="${LCORES}" --logflag=raid0rs &

sleep 1

print_banner 'Creating "malloc0" BDev'
"$SPDKRPC" --plugin raid0rs_plugin  bdev_malloc_create -b "malloc0" 64 4096

print_banner 'Creating "malloc1" BDev'
"$SPDKRPC" --plugin raid0rs_plugin  bdev_malloc_create -b "malloc1" 64 4096

print_banner 'Creating "malloc2" BDev'
"$SPDKRPC" --plugin raid0rs_plugin  bdev_malloc_create -b "malloc2" 64 4096

print_banner 'Creating "Raid0Rs" BDev'
RAID0RS_UUID="$("$SPDKRPC" --plugin raid0rs_plugin \
    bdev_raid0rs_create \
    "Raid0Rs" \
    -s 64KiB \
    -m "${CPUMASK}" \
    -c malloc0,malloc1,malloc2 \
    | jq -r .uuid)"
echo "Created Raid0Rs BDev with UUID: ${RAID0RS_UUID}"

if $NVMF_TARGET; then
    NVMF_NQN="nqn.2016-06.io.spdk:uuid:${RAID0RS_UUID}"
    NVMF_NS=1

    print_banner 'Adding TCP transport to target'
    "$SPDKRPC" --plugin raid0rs_plugin nvmf_create_transport -t tcp

    print_banner 'Creating NVMf subsystem'
    "$SPDKRPC" --plugin raid0rs_plugin nvmf_create_subsystem "${NVMF_NQN}" -a

    print_banner 'Creating NVMf namespace'
    "$SPDKRPC" --plugin raid0rs_plugin nvmf_subsystem_add_ns "${NVMF_NQN}" "Raid0Rs" -n "${NVMF_NS}" -u "${RAID0RS_UUID}"

    print_banner 'Adding TCP listener to subsystem'
    "$SPDKRPC" --plugin raid0rs_plugin nvmf_subsystem_add_listener "${NVMF_NQN}" -t tcp -a 127.0.0.1 -s 4420

    print_banner 'Connecting to NVMf subsystem'
    DEVICE=$(nvme connect -t tcp -n "${NVMF_NQN}" -a 127.0.0.1 -s 4420 -o json | jq -r .device)
    echo "Connected to NVMf subsystem with device: /dev/${DEVICE}"

    sleep 1

    print_banner "Formatting NVMf disk /dev/${DEVICE}n${NVMF_NS}"
    mkfs.ext4 "/dev/${DEVICE}n${NVMF_NS}"

    print_banner "Mounting NVMf disk /dev/${DEVICE}n${NVMF_NS}"
    mkdir -p /mnt/raid0rs
    mount -t ext4 "/dev/${DEVICE}n${NVMF_NS}" /mnt/raid0rs

    print_banner "Performing I/O on NVMf disk /dev/${DEVICE}"
    echo "This is the content of the mounted ${DEVICE} disk:" > /mnt/raid0rs/testfile
    cat /mnt/raid0rs/testfile

    print_banner "Unmounting NVMf disk /dev/${DEVICE}"
    umount /mnt/raid0rs

    print_banner "Disconnecting from NVMf subsystem"
    nvme disconnect -d "${DEVICE}"

    print_banner "Destroying NVMf namespace"
    "$SPDKRPC" --plugin raid0rs_plugin nvmf_subsystem_remove_ns "${NVMF_NQN}" "${NVMF_NS}"

    print_banner "Destroying NVMf subsystem"
    "$SPDKRPC" --plugin raid0rs_plugin nvmf_delete_subsystem "${NVMF_NQN}"
fi

if $UBLK_TARGET; then
    print_banner 'Creating ublk target'
    "$SPDKRPC" --plugin raid0rs_plugin ublk_create_target -m "${CPUMASK}"

    print_banner 'Creating ublk0 disk'
    "$SPDKRPC" --plugin raid0rs_plugin ublk_start_disk "Raid0Rs" 0

    print_banner 'Formatting ublkb0 disk'
    mkfs.ext4 /dev/ublkb0

    print_banner 'Mounting ublkb0 disk'
    mkdir -p /mnt/raid0rs
    mount -t ext4 /dev/ublkb0 /mnt/raid0rs

    print_banner 'Performing I/O on ublkb0 disk'
    echo "This is the content of the mounted ublk0 disk" > /mnt/raid0rs/testfile
    cat /mnt/raid0rs/testfile

    print_banner 'Unmounting ublkb0 disk'
    umount /mnt/raid0rs

    print_banner 'Deleting ublk0 disk'
    "$SPDKRPC" --plugin raid0rs_plugin ublk_stop_disk 0

    print_banner 'Deleting ublk target'
    "$SPDKRPC" --plugin raid0rs_plugin ublk_destroy_target
fi

print_banner 'Destroying "Raid0Rs" BDev'
"$SPDKRPC" --plugin raid0rs_plugin  bdev_raid0rs_delete "Raid0Rs"

print_banner 'Destroying "malloc2" BDev'
"$SPDKRPC" --plugin raid0rs_plugin  bdev_malloc_delete "malloc2"

print_banner 'Destroying "malloc1" BDev'
"$SPDKRPC" --plugin raid0rs_plugin  bdev_malloc_delete "malloc1"

print_banner 'Destroying "malloc0" BDev'
"$SPDKRPC" --plugin raid0rs_plugin  bdev_malloc_delete "malloc0"

print_banner 'Stopping "raid0rs" application'
"$SPDKRPC" --plugin raid0rs_plugin  spdk_kill_instance SIGINT
