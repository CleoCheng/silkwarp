cmake_minimum_required(VERSION 3.16)
project(silkwarp_napi LANGUAGES C CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)

set(SW_FFI_INCLUDE_DIR "${CMAKE_CURRENT_LIST_DIR}/../../../../../../crates/sw-ffi/include")
set(SW_FFI_OHOS_LIB "${CMAKE_CURRENT_LIST_DIR}/../../../libs/${OHOS_ARCH}/libsw_ffi.so")

add_library(sw_ffi SHARED IMPORTED)
set_target_properties(sw_ffi PROPERTIES IMPORTED_LOCATION "${SW_FFI_OHOS_LIB}")

add_library(silkwarp_napi SHARED
    napi_silkwarp.cpp
)

target_include_directories(silkwarp_napi PRIVATE
    "${SW_FFI_INCLUDE_DIR}"
)

target_link_libraries(silkwarp_napi PUBLIC
    sw_ffi
    libace_napi.z.so
    libace_ndk.z.so
    libnative_media_vdec.so
    libnative_media_core.so
    libnative_window.so
    libohaudio.so
    libhilog_ndk.z.so
)
