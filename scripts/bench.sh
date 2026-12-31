#!/usr/bin/env bash

set -euo pipefail

[ "$(id -u)" -ne 0 ] && exec sudo -E -H env PATH="${PATH}" "$0" "$@"

print_step() {
    echo ">>>> $1 <<<<"
}

run_fio() {
    local NAME="$1"
    local TEST="$2"
    local NJOBS="$3"
    local DURATION="$4"

    local FIO_CMD=(
        fio
        --name="${NAME}"
        --filename="/dev/ublkb${UBLK_ID}"
        --rw="$TEST"
        --bs="${BS}"
        --offset=0
        --numjobs="${NJOBS}"
        --time_based=1
        --runtime="${DURATION}"
        --ioengine=libaio
        --iodepth="${IODEPTH}"
    )

    local OUTFILE="${GITROOT}/bench/${TGT}_${CPUMASK}_${NAME}_${NUMJOB}.json"

    print_step "Running fio warmup: ${TEST}, jobs: ${NJOBS}, duration: ${DURATION}"
    "${FIO_CMD[@]}" --output="/dev/null"
    echo

    print_step "Running fio test: ${TEST}, jobs: ${NJOBS}, duration: ${DURATION}"
    "${FIO_CMD[@]}" --output="${OUTFILE}" --output-format=json
    echo

    local RESULTS
    read -r -a RESULTS < <(jq -r '[([.jobs[].read.bw_bytes] | add),([.jobs[].read.iops] | add),([.jobs[].write.bw_bytes] | add),([.jobs[].write.iops] | add)] | join(" ")' < "${OUTFILE}")

    local SUMMARY=("${TGT}" "${TEST}" "${NPROC}" "$NJOBS" "$DURATION" "${RESULTS[@]}")

    (echo "${SUMMARY[*]}" | tr ' ' ',') >> "${GITROOT}/bench/summary.csv"
}

bench_tgt() {
    local TGT_CMD=()
    if ${FLAMEGRAPH}; then
        FLAMEGRAPH_OUTPUT="${GITROOT}/bench/${TGT}_flamegraph.svg"
        rm "${FLAMEGRAPH_OUTPUT}" 2>/dev/null || true
        TGT_CMD=("$(command -v flamegraph)" -o "${FLAMEGRAPH_OUTPUT}" --ignore-status --)
    fi

    print_step "Starting target ${TGT} with cpumask: ${CPUMASK}"
    if [[ "${TGT}" == "spdk_tgt" ]]; then
        if [[ ! -x "${SPDK_TGT}" ]]; then
            echo "Error: SPDK target not found at ${SPDK_TGT}"
            exit 1
        fi
        TGT_CMD+=("${SPDK_TGT}")
    elif [[ "${TGT}" == "raid0rs" ]]; then
        if [[ ! -x "${RAID0RS_TGT}" ]]; then
            cargo build --release
        fi
        TGT_CMD+=("${RAID0RS_TGT}")
    fi

    TGT_CMD+=("--cpumask=${CPUMASK}")

    "${TGT_CMD[@]}" &

    sleep 1

    print_step "Starting and configuring RAID-0 array on target ${TGT}"

    "$SPDKRPC" --plugin raid0rs_plugin bdev_malloc_create -b "malloc0" 1024 4096
    "$SPDKRPC" --plugin raid0rs_plugin bdev_malloc_create -b "malloc1" 1024 4096

    if [[ "${TGT}" == "raid0rs" ]]; then
        "$SPDKRPC" --plugin raid0rs_plugin bdev_raid0rs_create "raid0" -s "${STRIPE_SIZE}" -c "malloc0,malloc1" -m "${CPUMASK}"
    elif [[ "${TGT}" == "spdk_tgt" ]]; then
        "$SPDKRPC" --plugin raid0rs_plugin bdev_raid_create -n "raid0" -z $((STRIPE_SIZE / 1024)) -r raid0 -b "malloc0 malloc1"
    fi

    sleep 1

    print_step "Starting and preparing ublk disk"

    "$SPDKRPC" --plugin raid0rs_plugin ublk_create_target -m "${CPUMASK}"
    local UBLK_ID
    UBLK_ID=$("$SPDKRPC" --plugin raid0rs_plugin ublk_start_disk "raid0" 0 -q "${NPROC}" -d "${QUEUEDEPTH}")

    print_step "Benchmarking disk /dev/ublkb${UBLK_ID}"
    for TEST in "${TESTS[@]}"; do
        for NUMJOB in "${NUMJOBS[@]}"; do
            run_fio "$TEST" "$TEST" "$NUMJOB" "${DURATION}"
        done
    done

    print_step "Benchmark completed"

    print_step "Cleaning up ublk disk"
    "$SPDKRPC" --plugin raid0rs_plugin ublk_stop_disk 0
    "$SPDKRPC" --plugin raid0rs_plugin ublk_destroy_target

    print_step "Cleaning up RAID-0 array"
    if [[ "${TGT}" == "spdk_tgt" ]]; then
        "$SPDKRPC" --plugin raid0rs_plugin bdev_raid_delete raid0
    elif [[ "${TGT}" == "raid0rs" ]]; then
        "$SPDKRPC" --plugin raid0rs_plugin bdev_raid0rs_delete raid0
    fi

    "$SPDKRPC" --plugin raid0rs_plugin bdev_malloc_delete "malloc1"
    "$SPDKRPC" --plugin raid0rs_plugin bdev_malloc_delete "malloc0"

    print_step "Stopping target ${TGT}"
    "$SPDKRPC" --plugin raid0rs_plugin spdk_kill_instance SIGINT
    sleep 1
}

count_bits() {
    local n=$(( $1 ))
    local count=0
    while [[ $n -ne 0 ]]; do
        ((count += n & 1))
        ((n >>= 1))
    done
    echo "$count"
}

GITROOT="$(git rev-parse --show-toplevel)"
SPDKRPC="${GITROOT}/scripts/spdk_rpc.sh"
SPDK_SYS_MANIFEST="$(cargo metadata --format-version 1 | jq -r '.packages[] | select(.name=="spdk-sys") | .manifest_path')"
SPDK_SYS_CONFIG="$(dirname "${SPDK_SYS_MANIFEST}")/config.toml"
SPDK_VERSION="$(toml get --raw "${SPDK_SYS_CONFIG}" spdk.version)"

BUILD_PROFILE=release

SPDK_TGT="${SPDK_SHARE_DIR:-"/usr/local/share/spdk-${SPDK_VERSION}"}/${BUILD_PROFILE}/bin/spdk_tgt"
RAID0RS_TGT="${GITROOT}/target/${BUILD_PROFILE}/raid0rs"

FLAMEGRAPH=false
CPUMASKS=(0x1 0x3 0xf)
TESTS=(randrw randwrite randread)
NUMJOBS=(1 2 4)
DURATION=120

IODEPTH=32
QUEUEDEPTH=128
STRIPE_SIZE=16384
BS=32767
TGTS=(raid0rs spdk_tgt)

while [[ $# -gt 0 ]]; do
    case "$1" in
    --cpumask|-m)
        if [[ -z "$2" ]]; then
            echo "Error: --affinity requires an argument"
            exit 1
        fi
        IFS=',' read -r -a CPUMASKS <<< "$2"
        shift 2
        ;;

    --flamegraph|-f)
        FLAMEGRAPH=true
        shift 1
        ;;

    --numjobs|-j)
        if [[ -z "$2" ]]; then
            echo "Error: --numjobs requires an argument"
            exit 1
        fi
        IFS=',' read -r -a NUMJOBS <<< "$2"
        shift 2
        ;;

    --targets|-t)
        if [[ -z "$2" ]]; then
            echo "Error: --target requires an argument"
            exit 1
        fi

        if [[ -n "$TGT" ]]; then
            echo "Error: target already specified"
            exit 1
        fi

        IFS=',' read -r -a TGTS <<< "$2"
        shift 2
        ;;

    --tests|-x)
        if [[ -z "$2" ]]; then
            echo "Error: --tests requires an argument"
            exit 1
        fi
        IFS=',' read -r -a TESTS <<< "$2"
        shift 2
        ;;

    *)
        echo "Unknown option: $1"
        exit 1
        ;;
    esac
done

rm -Rf "${GITROOT}/bench" || true
mkdir -p "${GITROOT}/bench"

for TGT in "${TGTS[@]}"; do
    for CPUMASK in "${CPUMASKS[@]}"; do
        NPROC=$(count_bits "${CPUMASK}")
        bench_tgt
    done
done

<"$GITROOT/bench/summary.csv" \
    awk -F "," -f "${GITROOT}/scripts/bench-summary.awk" \
    | sort -t "," -k "2,2" -k "3,3" -k "4,4" -k "1,1" \
    | column -s ',' -o '|' --table -N "APP,TEST,CORES,JOBS,TIME (s),READ B/W,READ IOPS,WRITE B/W,WRITE IOPS" \
    > "${GITROOT}/bench/summary.txt"
