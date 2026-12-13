#pragma once

#include "tapline/core/Module.h"

#include <memory>

namespace tapline::airplay
{
    // AirPlay 1 + 2 receiver (SonoraPlay engine): speakers through WASAPI, and the OBS feed at a gain of its own.
    std::unique_ptr<core::IFeatureModule> CreateReceiverModule();
}
