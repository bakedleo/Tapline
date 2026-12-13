find_package(GTest CONFIG REQUIRED)
add_executable(TaplineTests CoreTests.cpp FeedTests.cpp)
target_include_directories(TaplineTests PRIVATE ${CMAKE_SOURCE_DIR}/modules/airplay-receiver/src)
target_link_libraries(TaplineTests PRIVATE TaplineCore TaplineAirPlayReceiver SonoraEngine GTest::gtest GTest::gtest_main)
add_test(NAME TaplineTests COMMAND TaplineTests)

if (TAPLINE_BUILD_OBS_PLUGIN)
    add_subdirectory(obs-harness)
endif()
