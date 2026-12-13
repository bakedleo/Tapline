# The receiver engine: a fork of SonoraPlay (engine/sonoraplay, a git subtree of
# https://github.com/nrksu1tan/SonoraPlay). Its own CMakeLists.txt (the Qt app) is not used:
# Tapline builds two libraries from its sources.
#
#   AppleCore     the parts every Apple feature needs: DNS-SD/mDNS, HomeKit-style pairing (SRP, TLV8,
#                 Ed25519/X25519, ChaCha20-Poly1305 channels), binary plists, PTP clock, value store
#   SonoraEngine  the AirPlay 1 (RAOP) and AirPlay 2 receiver, decoding and WASAPI output

set(SP ${CMAKE_CURRENT_SOURCE_DIR}/sonoraplay)

add_library(AppleCore STATIC
    ${SP}/lib/LayerCake.cpp
    ${SP}/lib/dnssd.cpp
    ${SP}/lib/crypto.cpp
    ${SP}/lib/base64.cpp
    ${SP}/lib/libutils.cpp
    ${SP}/lib/Networking.cpp
    ${SP}/lib/airplay2/Ap2Crypto.cpp
    ${SP}/lib/airplay2/Tlv8.cpp
    ${SP}/lib/airplay2/Plist.cpp
    ${SP}/lib/airplay2/Srp.cpp
    ${SP}/lib/airplay2/Pairing.cpp
    ${SP}/lib/airplay2/SecureChannel.cpp
    ${SP}/lib/airplay2/PtpClock.cpp)
target_compile_features(AppleCore PUBLIC cxx_std_17)
target_compile_options(AppleCore PRIVATE -wd4996)
target_include_directories(AppleCore PUBLIC ${SP}/inc ${SP}/lib/Bonjour)
target_link_libraries(AppleCore PUBLIC OpenSSL::SSL OpenSSL::Crypto spdlog::spdlog Sockpp::sockpp-static
    ws2_32 iphlpapi dnsapi ole32 oleaut32 windowsapp)
target_include_directories(AppleCore PRIVATE ${SOCKPP_INCLUDE_DIRS})

add_library(SonoraEngine STATIC
    ${SP}/lib/RaopServer.cpp
    ${SP}/lib/RaopEndpoint.cpp
    ${SP}/lib/HairTunes.cpp
    ${SP}/lib/AlacDecoder.cpp
    ${SP}/lib/DmapParser.cpp
    ${SP}/lib/SuspendInhibitor.cpp
    ${SP}/lib/KeyboardHook.cpp
    ${SP}/lib/audio/AudioPlayer.cpp
    ${SP}/lib/audio/AudioProcessing.cpp
    ${SP}/lib/audio/Resampler.cpp
    ${SP}/lib/audio/OutputOptions.cpp
    ${SP}/lib/dsp/DspChain.cpp
    ${SP}/lib/dsp/Equalizer.cpp
    ${SP}/lib/dsp/Crossfeed.cpp
    ${SP}/lib/dsp/Leveler.cpp
    ${SP}/lib/dsp/PeakLimiter.cpp
    ${SP}/lib/airplay2/Ap2Decoder.cpp
    ${SP}/lib/airplay2/Ap2Playback.cpp
    ${SP}/lib/airplay2/Ap2AudioSession.cpp
    ${SP}/lib/airplay2/AirPlay2Handler.cpp
    ${SP}/lib/airplay2/FairPlaySetup.cpp
    ${SP}/lib/tap/PcmTap.cpp)
target_compile_options(SonoraEngine PRIVATE -wd4996)
target_compile_definitions(SonoraEngine PRIVATE SONORA_HAS_FFMPEG=1)
target_include_directories(SonoraEngine PRIVATE ${FFMPEG_INCLUDE_DIRS} ${SOCKPP_INCLUDE_DIRS})
target_link_directories(SonoraEngine PUBLIC ${FFMPEG_LIBRARY_DIRS})
target_link_libraries(SonoraEngine PUBLIC AppleCore ${FFMPEG_LIBRARIES} winmm avrt mfplat mfuuid strmiids bcrypt)
