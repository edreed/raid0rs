# This is a plugin for the SPDK's rpc.py JSON-RPC client that enables it to call into the `raid0rs`
# applications's RPC calls.
#
# To use it, add the path to `raid0rs` applications's `scripts` directory to the `PYTHONPATH`
# environment variable and specify the basename of this file to the `--plugin` option of `rpc.py`,
# e.g.
#
# ```sh
# PYTHONPATH="${PYTHONPATH}:${RAID0RS_DIR}/scripts" "${SPDK_DIR}/scripts/rpc.py" \
#   --plugin raid0rs_plugin ...
# ```
import re

from functools import partial
from spdk.rpc.cmd_parser import print_json

UNITS = {None: 1, "KiB": 2**10, "MiB": 2**20, "GiB": 2**30, "TiB": 2**40}

def parse_size(size):
    m = re.match(r'^([\d|\.]+)\s*((?:K|M|G|T)iB)?', str(size).strip())
    if m:
        num, unit = m.groups()
        return int(float(num) * UNITS[unit])
    raise ValueError("Invalid size specified")

def spdk_rpc_plugin_initialize(subparsers):
    def bdev_raid0rs_create(args):
        print_json(args.client.bdev_raid0rs_create(name=args.name,
                                                   uuid=args.uuid,
                                                   stripe_size=args.stripe_size,
                                                   cpu_mask=args.cpu_mask,
                                                   children=args.children))

    p = subparsers.add_parser('bdev_raid0rs_create',
                              help='Creates a Rust implementation of a RAID-0 block device.')
    p.add_argument('name', help='The name of the RAID-0 block device.')
    p.add_argument('-c',
                   '--children',
                   help="A comma-separated list of child block device names.",
                   type=partial(str.split, sep=','),
                   required=True)
    p.add_argument('-s',
                   '--stripe-size',
                   help="The stripe size, in bytes. This can be a bare number (e.g. 65536) or a number "
                       +"with unit suffix (e.g. 64KiB).",
                   type=parse_size,
                   required=True)
    p.add_argument('-m',
                   '--cpu-mask',
                   help="The CPU mask for worker thread placement.",
                   required=False)
    p.add_argument('-u',
                   '--uuid',
                   help="The UUID for the RAID-0 block device.",
                   required=False)
    p.set_defaults(func=bdev_raid0rs_create)

    def bdev_raid0rs_delete(args):
        print_json(args.client.bdev_raid0rs_delete(name=args.name))

    p = subparsers.add_parser('bdev_raid0rs_delete', help='Creates a Rust implementation of a RAID-0 block device.')
    p.add_argument('name',
                   help='The name of the RAID-0 block device.')
    p.set_defaults(func=bdev_raid0rs_delete)
