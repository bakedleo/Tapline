# The AirPlay receive feature: the SonoraPlay engine behind Tapline's module interface.
add_library(TaplineAirPlayReceiver STATIC
    src/AirPlayReceiver.cpp
    src/ObsFeed.cpp
    src/SongShare.cpp)
target_include_directories(TaplineAirPlayReceiver PUBLIC include PRIVATE src)
target_link_libraries(TaplineAirPlayReceiver PUBLIC TaplineCore PRIVATE SonoraEngine)
target_compile_options(TaplineAirPlayReceiver PRIVATE -wd4996)
target_compile_definitions(TaplineAirPlayReceiver PRIVATE TAPLINE_VERSION="${TAPLINE_VERSION}")
target_link_libraries(TaplineAirPlayReceiver PRIVATE winhttp ws2_32)
