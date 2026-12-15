#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SDK_DIR="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-$HOME/android-sdk}}"
NDK_DIR="${ANDROID_NDK_HOME:-$(ls -d "${SDK_DIR}"/ndk/* 2>/dev/null | sort -V | tail -n 1 || true)}"

if [ -z "${NDK_DIR}" ] || [ ! -d "${NDK_DIR}" ]; then
    echo "ERROR: Android NDK not found. Set ANDROID_NDK_HOME or install NDK under ${SDK_DIR}/ndk/" >&2
    exit 1
fi

HOST_TAG="linux-x86_64"
case "$(uname -s)-$(uname -m)" in
    Darwin-arm64) HOST_TAG="darwin-arm64" ;;
    Darwin-x86_64) HOST_TAG="darwin-x86_64" ;;
esac

TOOLCHAIN="${NDK_DIR}/toolchains/llvm/prebuilt/${HOST_TAG}/bin"
API_LEVEL="${ANDROID_API_LEVEL:-29}"
PROFILE="${RUST_PROFILE:-release}"
CARGO_FLAG=""
TARGET_SUBDIR="debug"
if [ "${PROFILE}" = "release" ]; then
    CARGO_FLAG="--release"
    TARGET_SUBDIR="release"
fi

JNI_DIR="${ROOT_DIR}/android/app/src/main/jniLibs"
ABIS=("${@:-arm64-v8a x86_64}")
if [ "$#" -eq 0 ]; then
    ABIS=(arm64-v8a x86_64)
fi

build_abi() {
    local abi="$1"
    local rust_target clang_bin env_key
    case "${abi}" in
        arm64-v8a)
            rust_target="aarch64-linux-android"
            clang_bin="${TOOLCHAIN}/aarch64-linux-android${API_LEVEL}-clang"
            env_key="CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER"
            ;;
        x86_64)
            rust_target="x86_64-linux-android"
            clang_bin="${TOOLCHAIN}/x86_64-linux-android${API_LEVEL}-clang"
            env_key="CARGO_TARGET_X86_64_LINUX_ANDROID_LINKER"
            ;;
        *)
            echo "Unsupported ABI: ${abi}" >&2
            exit 1
            ;;
    esac

    if [ ! -x "${clang_bin}" ]; then
        echo "ERROR: NDK clang wrapper not found: ${clang_bin}" >&2
        exit 1
    fi

    echo "==> Building corpeti-android-ffi for ${abi} (${rust_target}, ${PROFILE}, 16KB page-aligned)..."
    local rustflags="${RUSTFLAGS:-} -C link-arg=-Wl,-z,max-page-size=16384 -C link-arg=-Wl,-z,common-page-size=16384"
    env "${env_key}=${clang_bin}" \
        "CC_${rust_target//-/_}=${clang_bin}" \
        "AR_${rust_target//-/_}=${TOOLCHAIN}/llvm-ar" \
        "RUSTFLAGS=${rustflags}" \
        cargo build --manifest-path "${ROOT_DIR}/Cargo.toml" \
            -p corpeti-android-ffi \
            --target "${rust_target}" \
            ${CARGO_FLAG}

    mkdir -p "${JNI_DIR}/${abi}"
    cp -f "${ROOT_DIR}/target/${rust_target}/${TARGET_SUBDIR}/libcorpeti_android.so" \
          "${JNI_DIR}/${abi}/libcorpeti_android.so"
    "${TOOLCHAIN}/llvm-strip" --strip-unneeded "${JNI_DIR}/${abi}/libcorpeti_android.so" 2>/dev/null || true
    ls -lh "${JNI_DIR}/${abi}/libcorpeti_android.so"
}

for abi in "${ABIS[@]}"; do
    build_abi "${abi}"
done
