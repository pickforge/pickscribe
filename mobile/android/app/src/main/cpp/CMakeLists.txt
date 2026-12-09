cmake_minimum_required(VERSION 3.22.1)
project(pickscribe_whisper LANGUAGES C CXX)

# whisper.cpp at -O0 takes minutes per sentence, so debug app builds get optimized native code too.
set(CMAKE_BUILD_TYPE Release)

include(FetchContent)

# Newer than the desktop's v1.8.3, for the Hexagon NPU backend.
FetchContent_Declare(
    whisper
    URL https://github.com/ggml-org/whisper.cpp/archive/refs/tags/v1.9.6.tar.gz
    URL_HASH SHA256=7ab15dc88022d2425ad94dcffd8abbf1b6d7018089b4e48d6b40780738e0b445
    # Lets whisper_full reuse the encoding that language detection made, exposes the time and
    # fallback counters for the log, and fixes two NPU problems. The patch step runs only on a
    # fresh download, so delete android/app/.cxx after editing the patch.
    PATCH_COMMAND ${CMAKE_COMMAND} -DSOURCE=<SOURCE_DIR>
        -DPATCH=${CMAKE_CURRENT_SOURCE_DIR}/whisper-pickscribe.patch
        -P ${CMAKE_CURRENT_SOURCE_DIR}/patch-whisper.cmake
)

set(BUILD_SHARED_LIBS OFF CACHE BOOL "" FORCE)
set(WHISPER_BUILD_TESTS OFF CACHE BOOL "" FORCE)
set(WHISPER_BUILD_EXAMPLES OFF CACHE BOOL "" FORCE)
set(WHISPER_BUILD_SERVER OFF CACHE BOOL "" FORCE)
set(GGML_NATIVE OFF CACHE BOOL "" FORCE)
# The NDK ships OpenMP only as a shared library; ggml's own thread pool avoids packaging it.
set(GGML_OPENMP OFF CACHE BOOL "" FORCE)
if(ANDROID_ABI STREQUAL "arm64-v8a")
    set(GGML_CPU_ARM_ARCH "armv8.2-a+dotprod+fp16" CACHE STRING "" FORCE)
endif()

# Whisper runs about seven times faster on the Hexagon NPU of Snapdragon phones. Its backend
# needs Qualcomm's Hexagon SDK to build, so a build without HEXAGON_SDK_ROOT runs on the CPU.
set(PICKSCRIBE_NPU OFF)
if(ANDROID_ABI STREQUAL "arm64-v8a" AND HEXAGON_SDK_ROOT)
    set(PICKSCRIBE_NPU ON)
    set(GGML_HEXAGON ON CACHE BOOL "" FORCE)
    set(PREBUILT_LIB_DIR android_aarch64)
endif()

FetchContent_MakeAvailable(whisper)

add_library(pickscribe_whisper SHARED pickscribe_whisper.cpp)
target_link_libraries(pickscribe_whisper PRIVATE whisper log)
target_compile_options(pickscribe_whisper PRIVATE -O3 -fvisibility=hidden)
target_link_options(pickscribe_whisper PRIVATE -Wl,--gc-sections -Wl,-z,max-page-size=16384)

if(PICKSCRIBE_NPU)
    target_compile_definitions(pickscribe_whisper PRIVATE PICKSCRIBE_NPU)
    # The NPU loads its code, one library per Hexagon version, from the folder of this library.
    set(htp_versions v73 v75 v79 v81 v85)
    set(htp_skels)
    foreach(version ${htp_versions})
        add_dependencies(pickscribe_whisper htp-${version})
        list(APPEND htp_skels ${whisper_BINARY_DIR}/ggml/src/ggml-hexagon/libggml-htp-${version}.so)
    endforeach()
    add_custom_command(TARGET pickscribe_whisper POST_BUILD
        COMMAND ${CMAKE_COMMAND} -E copy ${htp_skels} $<TARGET_FILE_DIR:pickscribe_whisper>)
endif()
