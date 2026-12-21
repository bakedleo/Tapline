# The OBS source against a fake obs.dll (no OBS needed): see harness.cpp
add_library(fakeobs SHARED fakeobs.c)
set_target_properties(fakeobs PROPERTIES OUTPUT_NAME obs C_STANDARD 11)
target_include_directories(fakeobs PRIVATE compat ${CMAKE_SOURCE_DIR}/obs-plugin/compat ${TAPLINE_OBS_DIR}/libobs)
target_compile_definitions(fakeobs PRIVATE _CRT_SECURE_NO_WARNINGS)
target_compile_options(fakeobs PRIVATE /wd4201 /wd4244 /wd4267 /wd4100)

add_executable(TaplineObsHarness harness.cpp ${CMAKE_SOURCE_DIR}/obs-plugin/src/overlay-card.cpp)
target_include_directories(TaplineObsHarness PRIVATE ${CMAKE_SOURCE_DIR}/obs-plugin/compat ${CMAKE_SOURCE_DIR}/obs-plugin/src ${TAPLINE_OBS_DIR}/libobs)
target_compile_options(TaplineObsHarness PRIVATE /wd4201 /wd4244 /wd4267)
target_link_libraries(TaplineObsHarness PRIVATE TaplineCore fakeobs gdiplus shlwapi)
add_dependencies(TaplineObsHarness tapline-airplay)
# a changed plugin links the harness again, so that the copy below is never an old one
set_target_properties(TaplineObsHarness PROPERTIES LINK_DEPENDS $<TARGET_FILE:tapline-airplay>)
# the plugin next to the harness and the fake obs.dll
add_custom_command(TARGET TaplineObsHarness POST_BUILD
    COMMAND ${CMAKE_COMMAND} -E copy_if_different $<TARGET_FILE:tapline-airplay> $<TARGET_FILE_DIR:TaplineObsHarness>
    COMMAND ${CMAKE_COMMAND} -E copy_if_different $<TARGET_FILE:fakeobs> $<TARGET_FILE_DIR:TaplineObsHarness>)
add_test(NAME TaplineObsHarness COMMAND TaplineObsHarness WORKING_DIRECTORY $<TARGET_FILE_DIR:TaplineObsHarness>)
