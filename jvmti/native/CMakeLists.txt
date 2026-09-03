# Static native pieces linked into libheapstream.so (the Rust cdylib):
#   - LSPlant (ART method hooking) + its DexBuilder
#   - Dobby (inline hooker LSPlant delegates libart patching to)
#   - hs_shim: a C ABI over LSPlant's C++ API, called from Rust
#
# Driven by ../build.sh; not meant to be configured by hand. Requires
# CMake >= 3.28 and Ninja (LSPlant uses C++20 modules) and NDK r29+.
cmake_minimum_required(VERSION 3.28)
project(hs_native LANGUAGES C CXX ASM)

set(CMAKE_CXX_STANDARD 23)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_POSITION_INDEPENDENT_CODE ON)
set(CMAKE_CXX_VISIBILITY_PRESET hidden)
set(CMAKE_C_VISIBILITY_PRESET hidden)

set(THIRD_PARTY "${CMAKE_CURRENT_SOURCE_DIR}/../third_party")

# --- LSPlant (+ DexBuilder) -------------------------------------------------
set(LSPLANT_BUILD_SHARED OFF CACHE BOOL "" FORCE)
set(DEX_BUILDER_BUILD_SHARED OFF CACHE BOOL "" FORCE)
add_subdirectory("${THIRD_PARTY}/LSPlant/lsplant/src/main/jni" lsplant EXCLUDE_FROM_ALL)

# --- Dobby (LSPosed fork: builds cleanly with current NDKs) -------------------
set(DOBBY_GENERATE_SHARED OFF CACHE BOOL "" FORCE)
set(DOBBY_DEBUG OFF CACHE BOOL "" FORCE)
set(BUILD_EXAMPLE OFF CACHE BOOL "" FORCE)
set(BUILD_TEST OFF CACHE BOOL "" FORCE)
set(Plugin.SymbolResolver OFF CACHE BOOL "" FORCE)
set(Plugin.ImportTableReplace OFF CACHE BOOL "" FORCE)
set(Plugin.Android.BionicLinkerUtil OFF CACHE BOOL "" FORCE)
add_subdirectory("${THIRD_PARTY}/Dobby" dobby EXCLUDE_FROM_ALL)

# --- shim -------------------------------------------------------------------
add_library(hs_shim STATIC lsplant_shim.cpp)
target_include_directories(hs_shim PRIVATE
    "${THIRD_PARTY}/LSPlant/lsplant/src/main/jni/include"
    "${THIRD_PARTY}/Dobby/include")
target_link_libraries(hs_shim PUBLIC lsplant_static dobby log)

# Everything the Rust side needs, as archives, in one directory.
set(HS_ARCHIVE_DIR "${CMAKE_BINARY_DIR}/archives")
add_custom_target(hs_archives ALL
    COMMAND ${CMAKE_COMMAND} -E make_directory "${HS_ARCHIVE_DIR}"
    COMMAND ${CMAKE_COMMAND} -E copy_if_different
        $<TARGET_FILE:hs_shim>
        $<TARGET_FILE:lsplant_static>
        $<TARGET_FILE:dex_builder_static>
        $<TARGET_FILE:dobby>
        "${HS_ARCHIVE_DIR}/"
    DEPENDS hs_shim lsplant_static dex_builder_static dobby
    COMMENT "Collecting static archives into ${HS_ARCHIVE_DIR}")
