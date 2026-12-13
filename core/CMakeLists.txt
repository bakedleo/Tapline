# TaplineCore: what every Tapline feature module shares (settings, logging, RPC to the app,
# the OBS feed ring, the module interface). Apple protocol pieces come from AppleCore (engine/).

add_library(TaplineCore STATIC
    src/Paths.cpp
    src/Log.cpp
    src/Settings.cpp
    src/Rpc.cpp
    src/AudioRing.cpp
    src/Network.cpp)
target_include_directories(TaplineCore PUBLIC include ${CMAKE_SOURCE_DIR}/shared/include)
target_link_libraries(TaplineCore PUBLIC AppleCore nlohmann_json::nlohmann_json spdlog::spdlog shell32 advapi32 iphlpapi ws2_32 ole32)
