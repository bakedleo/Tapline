# Updates: the service's check of the Forgejo releases (low-privilege account), and the TaplineUpdate
# service (LocalSystem) that verifies and installs what the check downloaded.
add_library(TaplineUpdater STATIC
    src/Updater.cpp
    src/UpdateService.cpp
    src/Minisign.cpp)
target_include_directories(TaplineUpdater PUBLIC include PRIVATE src)
target_link_libraries(TaplineUpdater PUBLIC TaplineCore PRIVATE OpenSSL::Crypto winhttp wtsapi32 userenv advapi32)
target_compile_definitions(TaplineUpdater PRIVATE TAPLINE_VERSION="${TAPLINE_VERSION}")
