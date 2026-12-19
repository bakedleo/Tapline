#include "Minisign.h"

#include <openssl/evp.h>

#include <fstream>
#include <sstream>
#include <vector>

namespace tapline::updater
{
    namespace
    {
        // the public half of the release key (C:\Users\<you>\.tapline\release.pub on the release PC; key id E9383073E1E0F317)
        constexpr char ReleaseKeyBase64[] = "RWQX8+DhczA46aUmHTbzqzsrS/Ebz0vhsaR+ghBFWtP+lCUQFjl9KhPs";

        bool Base64Decode(const std::string& in, std::vector<uint8_t>& out)
        {
            out.clear();
            int value = 0, bits = 0;

            for (char c : in)
            {
                int d;

                if (c >= 'A' && c <= 'Z') d = c - 'A';
                else if (c >= 'a' && c <= 'z') d = c - 'a' + 26;
                else if (c >= '0' && c <= '9') d = c - '0' + 52;
                else if (c == '+') d = 62;
                else if (c == '/') d = 63;
                else if (c == '=' || c == '\r' || c == '\n' || c == ' ') continue;
                else return false;
                value = (value << 6) | d;
                bits += 6;

                if (bits >= 8)
                {
                    bits -= 8;
                    out.push_back(static_cast<uint8_t>((value >> bits) & 0xFF));
                }
            }
            return true;
        }

        bool Ed25519Verify(const std::array<uint8_t, 32>& key, const uint8_t* sig, const uint8_t* msg, size_t len)
        {
            EVP_PKEY* pkey = EVP_PKEY_new_raw_public_key(EVP_PKEY_ED25519, nullptr, key.data(), key.size());

            if (!pkey)
            {
                return false;
            }
            EVP_MD_CTX* ctx = EVP_MD_CTX_new();
            const bool ok = ctx && EVP_DigestVerifyInit(ctx, nullptr, nullptr, nullptr, pkey) == 1 &&
                EVP_DigestVerify(ctx, sig, 64, msg, len) == 1;
            EVP_MD_CTX_free(ctx);
            EVP_PKEY_free(pkey);
            return ok;
        }

        std::vector<std::string> Lines(const std::string& text)
        {
            std::vector<std::string> lines;
            std::istringstream in(text);
            std::string line;

            while (std::getline(in, line))
            {
                if (!line.empty() && line.back() == '\r')
                {
                    line.pop_back();
                }
                lines.push_back(line);
            }
            return lines;
        }

        std::string ReadAll(const std::filesystem::path& file)
        {
            std::ifstream in(file, std::ios::binary);
            std::ostringstream s;
            s << in.rdbuf();
            return s.str();
        }
    }

    bool ParsePublicKey(const std::string& base64, PublicKey& key)
    {
        std::vector<uint8_t> raw;

        if (!Base64Decode(base64, raw) || raw.size() != 42 || raw[0] != 'E' || raw[1] != 'd')
        {
            return false;
        }
        std::copy(raw.begin() + 2, raw.begin() + 10, key.id.begin());
        std::copy(raw.begin() + 10, raw.end(), key.key.begin());
        return true;
    }

    bool Verify(const PublicKey& key, const std::string& data, const std::string& signatureFile, std::string& trustedComment,
        std::string& error)
    {
        const auto lines = Lines(signatureFile);
        const std::string prefix = "trusted comment: ";

        if (lines.size() < 4 || lines[2].rfind(prefix, 0) != 0)
        {
            error = "the signature file is not a minisign signature";
            return false;
        }
        std::vector<uint8_t> sig, global;

        if (!Base64Decode(lines[1], sig) || sig.size() != 74 || !Base64Decode(lines[3], global) || global.size() != 64)
        {
            error = "the signature is damaged";
            return false;
        }
        if (!std::equal(key.id.begin(), key.id.end(), sig.begin() + 2))
        {
            error = "signed with another key";
            return false;
        }
        const bool prehashed = sig[0] == 'E' && sig[1] == 'D';
        const bool legacy = sig[0] == 'E' && sig[1] == 'd';

        if (!prehashed && !legacy)
        {
            error = "unknown signature algorithm";
            return false;
        }
        std::vector<uint8_t> message(data.begin(), data.end());

        if (prehashed)
        {
            uint8_t hash[64];
            unsigned int size = 0;

            if (EVP_Digest(data.data(), data.size(), hash, &size, EVP_blake2b512(), nullptr) != 1 || size != 64)
            {
                error = "BLAKE2b is not available";
                return false;
            }
            message.assign(hash, hash + 64);
        }
        if (!Ed25519Verify(key.key, sig.data() + 10, message.data(), message.size()))
        {
            error = "the signature does not match the file";
            return false;
        }
        // the trusted comment is signed together with the signature
        const std::string comment = lines[2].substr(prefix.size());
        std::vector<uint8_t> both(sig.begin() + 10, sig.end());
        both.insert(both.end(), comment.begin(), comment.end());

        if (!Ed25519Verify(key.key, global.data(), both.data(), both.size()))
        {
            error = "the signed comment was changed";
            return false;
        }
        trustedComment = comment;
        return true;
    }

    std::string Sha256File(const std::filesystem::path& file)
    {
        std::ifstream in(file, std::ios::binary);

        if (!in)
        {
            return {};
        }
        EVP_MD_CTX* ctx = EVP_MD_CTX_new();
        EVP_DigestInit_ex(ctx, EVP_sha256(), nullptr);
        std::vector<char> buffer(1 << 16);

        while (in)
        {
            in.read(buffer.data(), buffer.size());

            if (in.gcount() > 0)
            {
                EVP_DigestUpdate(ctx, buffer.data(), static_cast<size_t>(in.gcount()));
            }
        }
        uint8_t hash[32];
        unsigned int size = 0;
        EVP_DigestFinal_ex(ctx, hash, &size);
        EVP_MD_CTX_free(ctx);
        static const char* hex = "0123456789abcdef";
        std::string out;

        for (unsigned int i = 0; i < size; i++)
        {
            out += hex[hash[i] >> 4];
            out += hex[hash[i] & 15];
        }
        return out;
    }

    const PublicKey& ReleaseKey()
    {
        static const PublicKey key = [] {
            PublicKey k;
            ParsePublicKey(ReleaseKeyBase64, k);
            return k;
        }();
        return key;
    }

    bool VerifyRelease(const std::filesystem::path& msi, const std::filesystem::path& sums, const std::filesystem::path& signature,
        const std::string& version, std::string& error)
    {
        const std::string sumsText = ReadAll(sums);
        std::string comment;

        if (sumsText.empty() || !Verify(ReleaseKey(), sumsText, ReadAll(signature), comment, error))
        {
            if (error.empty())
            {
                error = "SHA256SUMS is missing";
            }
            return false;
        }
        // the signed comment names the version: an old signed release can't be passed off as this one
        const std::string tag = "version:" + version;
        const size_t at = comment.find(tag);

        if (at == std::string::npos || (at + tag.size() < comment.size() && comment[at + tag.size()] != '\t' && comment[at + tag.size()] != ' '))
        {
            error = "the signature is for another version";
            return false;
        }
        const std::string hash = Sha256File(msi);

        for (const auto& line : Lines(sumsText))
        {
            // "<hex>  <name>" (sha256sum format; "*" marks binary mode)
            const size_t space = line.find(' ');

            if (space == std::string::npos)
            {
                continue;
            }
            std::string name = line.substr(space);
            name.erase(0, name.find_first_not_of(" *"));

            if (name == msi.filename().string())
            {
                if (_stricmp(line.substr(0, space).c_str(), hash.c_str()) == 0 && !hash.empty())
                {
                    return true;
                }
                error = "the installer's checksum does not match";
                return false;
            }
        }
        error = "the installer is not listed in SHA256SUMS";
        return false;
    }

    int CompareVersions(const std::string& a, const std::string& b)
    {
        auto parts = [](const std::string& v) {
            std::vector<int> p;
            std::istringstream in(v.size() && (v[0] == 'v' || v[0] == 'V') ? v.substr(1) : v);
            std::string piece;

            while (std::getline(in, piece, '.'))
            {
                p.push_back(atoi(piece.c_str()));
            }
            p.resize(4, 0);
            return p;
        };
        const auto pa = parts(a), pb = parts(b);

        for (size_t i = 0; i < 4; i++)
        {
            if (pa[i] != pb[i])
            {
                return pa[i] < pb[i] ? -1 : 1;
            }
        }
        return 0;
    }
}
