#pragma once

#include "tapline/core/Module.h"

#include <memory>

namespace tapline::updater
{
    // the "update" module of the Tapline service: checks the releases, downloads and verifies an update,
    // and asks the TaplineUpdate service to install it when nothing plays
    std::unique_ptr<core::IFeatureModule> CreateUpdaterModule();

    // TaplineService.exe --update-service: the TaplineUpdate service (LocalSystem, started on demand)
    int RunUpdateService();
    // TaplineService.exe --apply-update install|rollback MSI VERSION: the copy the update service starts
    // (runs Windows Installer, then opens the tray app again)
    int ApplyUpdate(int argc, wchar_t** argv);
}
