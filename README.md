# Raid0Rs

An application implementing a RAID 0 block device target over NVMe-oF or `ublk` using Rust
(through [`rust-spdk`]) and the Storage Performance Development Kit (SPDK).

## Usage

First, install the SPDK as described in [`rust-spdk` / Usage][RSUS].

Build and start the `raid0rs` application using 3 RAM disks for a RAID-0 array. You can use the
`spdk_rpc.sh` script in the `scripts` directory to invoke JSON-RPC calls to configure the application.

```sh
# Start the `raid0rs` application
cargo run -- --lcores="${LCORES}" &

# Create 3 RAM disks for backing storage
./scripts/spdk_rpc.sh --plugin raid0rs_plugin  bdev_malloc_create -b "malloc0" 64 4096
./scripts/spdk_rpc.sh --plugin raid0rs_plugin  bdev_malloc_create -b "malloc1" 64 4096
./scripts/spdk_rpc.sh --plugin raid0rs_plugin  bdev_malloc_create -b "malloc2" 64 4096

# Create the RAID 0 disk
RAID0RS_UUID="$(./scripts/spdk_rpc.sh --plugin raid0rs_plugin \
    bdev_raid0rs_create \
    "Raid0Rs" \
    -s 64KiB \
    -m "${CPUMASK}" \
    -c malloc0,malloc1,malloc2 \
    | jq -r .uuid)"
```

Use the NVMe-oF target.

```sh
NVMF_NQN="nqn.2016-06.io.spdk:uuid:${RAID0RS_UUID}"
NVMF_NS=1

# Setup the NVMe-oF target
./scripts/spdk_rpc.sh --plugin raid0rs_plugin nvmf_create_transport -t tcp
./scripts/spdk_rpc.sh --plugin raid0rs_plugin nvmf_create_subsystem "${NVMF_NQN}" -a
./scripts/spdk_rpc.sh --plugin raid0rs_plugin nvmf_subsystem_add_ns "${NVMF_NQN}" "Raid0Rs" -n "${NVMF_NS}" -u "${RAID0RS_UUID}"
./scripts/spdk_rpc.sh --plugin raid0rs_plugin nvmf_subsystem_add_listener "${NVMF_NQN}" -t tcp -a 127.0.0.1 -s 4420

# Connect to the NVMe-oF target
DEVICE=$(nvme connect -t tcp -n "${NVMF_NQN}" -a 127.0.0.1 -s 4420 -o json | jq -r .device)
sleep 1

# Format and mount the RAID 0 disk
mkfs.ext4 "/dev/${DEVICE}n${NVMF_NS}"
mkdir -p /mnt/raid0rs
mount -t ext4 "/dev/${DEVICE}n${NVMF_NS}" /mnt/raid0rs

# Use the NVMe-oF RAID 0 target and then clean up
umount /mnt/raid0rs
nvme disconnect -d "${DEVICE}"
./scripts/spdk_rpc.sh --plugin raid0rs_plugin nvmf_subsystem_remove_ns "${NVMF_NQN}" "${NVMF_NS}"
./scripts/spdk_rpc.sh --plugin raid0rs_plugin nvmf_delete_subsystem "${NVMF_NQN}"
```

Use the `ublk` target.

```sh
# Setup the `ublk` target
./scripts/spdk_rpc.sh --plugin raid0rs_plugin ublk_create_target -m "${CPUMASK}"
./scripts/spdk_rpc.sh --plugin raid0rs_plugin ublk_start_disk "Raid0Rs" 0

# Format and mount the RAID 0 disk
mkfs.ext4 /dev/ublkb0
mkdir -p /mnt/raid0rs
mount -t ext4 /dev/ublkb0 /mnt/raid0rs

# Use the `ublk` RAID 0 target and then clean up
umount /mnt/raid0rs
./scripts/spdk_rpc.sh --plugin raid0rs_plugin ublk_stop_disk 0
./scripts/spdk_rpc.sh --plugin raid0rs_plugin ublk_destroy_target
```

Clean up and shutdown the application when done.

```sh
./scripts/spdk_rpc.sh --plugin raid0rs_plugin  bdev_raid0rs_delete "Raid0Rs"

./scripts/spdk_rpc.sh --plugin raid0rs_plugin  bdev_malloc_delete "malloc2"
./scripts/spdk_rpc.sh --plugin raid0rs_plugin  bdev_malloc_delete "malloc1"
./scripts/spdk_rpc.sh --plugin raid0rs_plugin  bdev_malloc_delete "malloc0"

./scripts/spdk_rpc.sh --plugin raid0rs_plugin  spdk_kill_instance SIGINT
```

## License

Licensed under the [MIT license](LICENSE).

## Contributing

**COMING SOON**

[`rust-spdk`]: https://github.com/edreed/rust-spdk
[RSUS]: https://github.com/edreed/rust-spdk/tree/main#usage
