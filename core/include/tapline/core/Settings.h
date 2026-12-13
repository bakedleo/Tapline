#pragma once

#include <nlohmann/json.hpp>

#include <filesystem>
#include <functional>
#include <mutex>
#include <string>
#include <vector>

namespace tapline::core
{
    using json = nlohmann::json;

    // The settings of the service and its modules: one JSON document, one section per module
    // ("receiver", "speakers", "obs", ...). Thread-safe. Saved atomically (write to .tmp, then replace).
    //
    // Modules register their defaults; a value missing in the file gets the default, a value of the wrong type
    // is replaced by the default, so a hand-edited file can never break the service.
    class Settings
    {
    public:
        using Listener = std::function<void(const std::string& section, const json& value)>;

        explicit Settings(std::filesystem::path path);

        void RegisterDefaults(const std::string& section, json defaults);
        bool Load();
        bool Save();

        json Get(const std::string& section) const;
        json GetAll() const;

        // merges patch into the section (only keys that exist in the defaults, with the same type);
        // returns the new section, saves and notifies listeners when something changed
        json Patch(const std::string& section, const json& patch);

        // a section without defaults: stored as given (lists, identities)
        void SetRaw(const std::string& section, json value);

        // removes a section (an old one, after its values moved elsewhere)
        void Remove(const std::string& section);

        void Subscribe(Listener listener);

        // a value with the shape of defaults: missing or mistyped leaves get the default, unknown keys go
        static json Conform(const json& defaults, const json& value) { return Merge(defaults, value); }

        const std::filesystem::path& Path() const noexcept { return m_path; }

    private:
        static json Merge(const json& defaults, const json& value);
        void Notify(const std::string& section, const json& value);

        const std::filesystem::path m_path;
        mutable std::mutex m_mtx;
        json m_defaults = json::object();
        json m_values = json::object();
        std::vector<Listener> m_listeners;
    };
}
