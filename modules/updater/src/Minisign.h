#pragma once

#include <array>
#include <cstdint>
#include <filesystem>
#include <string>

namespace tapline::updater
{
    // minisign (https://jedisct1.github.io/minisign/) public keys and signatures, verified with OpenSSL
    struct PublicKey
    {
        std::array<uint8_t, 8> id{};
        std::array<uint8_t, 32> key{};
    };

    // the base64 line of a minisign public key ("RWQ...")
    bool ParsePublicKey(const std::string& base64, PublicKey& key);

    // checks a .minisig file's text against the signed data; on success, trustedComment is the signed comment
    bool Verify(const PublicKey& key, const std::string& data, const std::string& signatureFile, std::string& trustedComment,
        std::string& error);

    // lowercase hex SHA-256 of a file ("" if it can't be read)
    std::string Sha256File(const std::filesystem::path& file);

    // Tapline's release key (the private half stays on the release PC)
    const PublicKey& ReleaseKey();

    // checks a downloaded release: SHA256SUMS signed by the release key for this version, and the MSI's hash in it
    bool VerifyRelease(const std::filesystem::path& msi, const std::filesystem::path& sums, const std::filesystem::path& signature,
        const std::string& version, std::string& error);

    // "1.2.3" > "1.2.0"
    int CompareVersions(const std::string& a, const std::string& b);
}
