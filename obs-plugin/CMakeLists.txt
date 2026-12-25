# The Tapline AirPlay source for OBS Studio (C, no Qt). It builds against the libobs headers
# (fetched by tools/fetch-obs.ps1 into third_party/obs-studio) and an import library generated from obs.def.
set(TAPLINE_OBS_DIR "${CMAKE_SOURCE_DIR}/third_party/obs-studio" CACHE PATH "obs-studio source (libobs headers)")

if (NOT EXISTS "${TAPLINE_OBS_DIR}/libobs/obs-module.h")
    message(FATAL_ERROR "libobs headers not found in ${TAPLINE_OBS_DIR}: run tools/fetch-obs.ps1, or -DTAPLINE_BUILD_OBS_PLUGIN=OFF")
endif()

set(OBS_IMPORT_LIB ${CMAKE_CURRENT_BINARY_DIR}/obs.lib)
add_custom_command(OUTPUT ${OBS_IMPORT_LIB}
    COMMAND lib /nologo /machine:x64 /def:${CMAKE_CURRENT_SOURCE_DIR}/obs.def /out:${OBS_IMPORT_LIB}
    DEPENDS ${CMAKE_CURRENT_SOURCE_DIR}/obs.def
    COMMENT "Generating obs.lib")
add_custom_target(obs_import_lib DEPENDS ${OBS_IMPORT_LIB})

add_library(tapline-airplay MODULE src/plugin.c src/tapline-source.c src/tapline-common.c
    src/tapline-overlay.cpp src/overlay-card.cpp src/tapline-video.cpp src/tapline-airplay.rc)
add_dependencies(tapline-airplay obs_import_lib)
set_target_properties(tapline-airplay PROPERTIES C_STANDARD 11 CXX_STANDARD 20 PREFIX "")
target_include_directories(tapline-airplay PRIVATE
    compat
    ${TAPLINE_OBS_DIR}/libobs
    ${CMAKE_SOURCE_DIR}/shared/include)
target_compile_definitions(tapline-airplay PRIVATE TAPLINE_PLUGIN_VERSION="${TAPLINE_VERSION}" _CRT_SECURE_NO_WARNINGS)
target_compile_options(tapline-airplay PRIVATE /wd4201 /wd4244 /wd4267)
target_link_libraries(tapline-airplay PRIVATE ${OBS_IMPORT_LIB} gdiplus shlwapi dxguid)
