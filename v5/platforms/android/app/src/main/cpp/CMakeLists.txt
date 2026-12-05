cmake_minimum_required(VERSION 3.22.1)
project(silkwarp_jni LANGUAGES C CXX)

set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)

# Canonical C99 header from Rust sw-ffi crate
set(SW_FFI_INCLUDE_DIR "${CMAKE_CURRENT_LIST_DIR}/../../../../../../crates/sw-ffi/include")
set(SW_FFI_JNI_LIB "${CMAKE_CURRENT_LIST_DIR}/../jniLibs/${ANDROID_ABI}/libsw_ffi.so")

add_library(sw_ffi SHARED IMPORTED)
set_target_properties(sw_ffi PROPERTIES IMPORTED_LOCATION "${SW_FFI_JNI_LIB}")

add_library(silkwarp_jni SHARED
    silkwarp_jni.cpp
)

target_include_directories(silkwarp_jni PRIVATE
    "${SW_FFI_INCLUDE_DIR}"
)

find_library(log-lib log)

target_link_libraries(silkwarp_jni
    sw_ffi
    ${log-lib}
)
