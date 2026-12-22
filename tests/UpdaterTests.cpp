// The updater's checks of a signed release (made by tools/sign-release.ps1 with a test key in the test data).
#include "Minisign.h"
#include "UpdateFiles.h"

#include <gtest/gtest.h>

#include <fstream>

using namespace tapline::updater;

namespace
{
    // a test key pair (not the release key): made by tests/data/make-test-signature.mjs
    const char* TestPublicKey = "RWQBAgMEBQYHCOpKbGPinFIKvvVQexMuxfmVR3auvr57kkIe6mkURtIs";

    std::string Read(const std::string& name)
    {
        std::ifstream in(std::string(TAPLINE_TEST_DATA) + "/" + name, std::ios::binary);
        return std::string(std::istreambuf_iterator<char>(in), {});
    }
}

TEST(Updater, VersionsCompare)
{
    EXPECT_GT(CompareVersions("0.1.18", "0.1.17"), 0);
    EXPECT_LT(CompareVersions("0.1.9", "0.1.10"), 0);
    EXPECT_EQ(CompareVersions("v1.2", "1.2.0"), 0);
}

TEST(Updater, ReleaseKeyParses)
{
    PublicKey k;
    EXPECT_TRUE(ParsePublicKey("RWQX8+DhczA46aUmHTbzqzsrS/Ebz0vhsaR+ghBFWtP+lCUQFjl9KhPs", k));
    EXPECT_EQ(ReleaseKey().id, k.id);
}

TEST(Updater, SignatureChecks)
{
    PublicKey key;
    ASSERT_TRUE(ParsePublicKey(TestPublicKey, key));
    const std::string sums = Read("SHA256SUMS");
    const std::string sig = Read("SHA256SUMS.minisig");
    ASSERT_FALSE(sums.empty());
    std::string comment, error;
    EXPECT_TRUE(Verify(key, sums, sig, comment, error)) << error;
    EXPECT_NE(comment.find("version:9.9.9"), std::string::npos);

    std::string changed = sums;
    changed[0] = changed[0] == 'a' ? 'b' : 'a';
    EXPECT_FALSE(Verify(key, changed, sig, comment, error));

    // an edited trusted comment (another version) is caught
    std::string forged = sig;
    forged.replace(forged.find("version:9.9.9"), 13, "version:9.9.8");
    EXPECT_FALSE(Verify(key, sums, forged, comment, error));

    // the release key does not accept it
    EXPECT_FALSE(Verify(ReleaseKey(), sums, sig, comment, error));
}

TEST(Updater, FailedInstallIsNotRepeated)
{
    using tapline::core::json;
    const json failed = { { "ok", false }, { "failedVersion", "0.2.0" }, { "time", 1000000 } };
    EXPECT_TRUE(InstallFailedRecently(failed, "0.2.0", 1000060));
    EXPECT_FALSE(InstallFailedRecently(failed, "0.2.1", 1000060));            // a newer one is tried
    EXPECT_FALSE(InstallFailedRecently(failed, "0.2.0", 1000000 + 86400));    // again after a day
    EXPECT_FALSE(InstallFailedRecently({ { "ok", true }, { "failedVersion", "" }, { "time", 1000000 } }, "0.2.0", 1000060));
    EXPECT_FALSE(InstallFailedRecently(json::object(), "0.2.0", 1000060));
    EXPECT_FALSE(InstallFailedRecently({ { "ok", false }, { "time", 1000000 } }, "0.2.0", 1000060));   // an older updater's result
}
