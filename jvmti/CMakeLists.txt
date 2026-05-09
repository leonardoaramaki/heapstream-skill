cmake_minimum_required(VERSION 3.10)
project(heapstream_agent C)

# Shared library loaded into app process via JVMTI attach-agent
add_library(heapstream SHARED heapstream_agent.c)

# jvmti.h lives in this directory (copied from JDK; ART implements the same spec)
target_include_directories(heapstream PRIVATE ${CMAKE_CURRENT_SOURCE_DIR})

# Link android log for __android_log_print
target_link_libraries(heapstream log)

# Strip symbols in release for smaller .so
if(CMAKE_BUILD_TYPE STREQUAL "Release")
    set_target_properties(heapstream PROPERTIES
        LINK_FLAGS "-s"
    )
endif()
