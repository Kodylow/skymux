cmake_minimum_required(VERSION 3.22.1)
project(skymux_jni C)

add_library(skymux_ffi SHARED IMPORTED)
set_target_properties(skymux_ffi PROPERTIES
    IMPORTED_LOCATION "${CMAKE_CURRENT_SOURCE_DIR}/../jniLibs/${ANDROID_ABI}/libskymux_ffi.so"
)

add_library(skymux_jni SHARED skymux_jni.c)
target_include_directories(skymux_jni PRIVATE
    "${CMAKE_CURRENT_SOURCE_DIR}/../../../../../../crates/skymux-ffi/include"
)
target_link_options(skymux_jni PRIVATE 
    "-Wl,-z,max-page-size=16384"
    "-Wl,-z,common-page-size=16384"
)
target_link_libraries(skymux_jni skymux_ffi log)
