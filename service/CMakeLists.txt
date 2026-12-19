add_executable(TaplineService src/main.cpp src/ServiceHost.cpp src/TaplineService.rc)
target_link_libraries(TaplineService PRIVATE TaplineCore TaplineAirPlayReceiver TaplineUpdater SonoraEngine)
target_compile_definitions(TaplineService PRIVATE TAPLINE_VERSION="${TAPLINE_VERSION}")
target_compile_options(TaplineService PRIVATE -wd4996)
