# Wrap the OpenHarmony SDK's CMake toolchain for repositories that need CMake
# to treat the target as a Unix platform.
#
# OpenHarmony's toolchain sets CMAKE_SYSTEM_NAME=OHOS. CMake has no built-in
# OHOS platform module, so it leaves UNIX unset and aws-lc's CMakeLists.txt
# skips the aarch64 assembly sources gated on UNIX even though the OHOS clang
# defines __linux__/__aarch64__ and the C headers select those native backends.
# Including the SDK toolchain first preserves its compiler, target, sysroot,
# and flags; then identifying the system as Linux makes CMake define UNIX so
# the assembly sources are compiled into libcrypto.a.

if(NOT DEFINED ENV{OHOS_NATIVE_SDK} OR "$ENV{OHOS_NATIVE_SDK}" STREQUAL "")
    message(FATAL_ERROR "OHOS_NATIVE_SDK must be set for the OpenHarmony CMake toolchain wrapper")
endif()

set(_codewhale_ohos_sdk "$ENV{OHOS_NATIVE_SDK}")
set(_codewhale_ohos_sdk_toolchain "${_codewhale_ohos_sdk}/build/cmake/ohos.toolchain.cmake")
if(NOT EXISTS "${_codewhale_ohos_sdk_toolchain}")
    message(FATAL_ERROR "OpenHarmony SDK CMake toolchain is missing: ${_codewhale_ohos_sdk_toolchain}")
endif()

include("${_codewhale_ohos_sdk_toolchain}")

if(CMAKE_SYSTEM_NAME STREQUAL "OHOS")
    # Linux is the closest built-in CMake platform for this Linux-like musl
    # target. The actual compiler target and sysroot remain the SDK's.
    set(CMAKE_SYSTEM_NAME Linux)
endif()

unset(_codewhale_ohos_sdk)
unset(_codewhale_ohos_sdk_toolchain)
