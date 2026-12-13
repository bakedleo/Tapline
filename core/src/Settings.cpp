#include "tapline/core/Settings.h"

#include <spdlog/spdlog.h>
#include <fstream>
#include <sstream>
#include <windows.h>

namespace tapline::core
{
    Settings::Settings(std::filesystem::path path)
        : m_path(std::move(path))
    {
    }

    void Settings::RegisterDefaults(const std::string& section, json defaults)
    {
        const std::lock_guard<std::mutex> guard(m_mtx);
        m_defaults[section] = defaults;
        m_values[section] = Merge(defaults, m_values.contains(section) ? m_values[section] : json::object());
    }

    json Settings::Merge(const json& defaults, const json& value)
    {
        if (!defaults.is_object())
        {
            // a leaf: the value counts if it has the default's type (any number for a number)
            const bool sameType = value.type() == defaults.type() ||
                (value.is_number() && defaults.is_number());
            return sameType ? value : defaults;
        }
        json result = json::object();

        for (auto it = defaults.begin(); it != defaults.end(); ++it)
        {
            if (value.is_object() && value.contains(it.key()))
            {
                result[it.key()] = Merge(it.value(), value.at(it.key()));
            }
            else
            {
                result[it.key()] = it.value();
            }
        }
        return result;
    }

    bool Settings::Load()
    {
        json file;

        try
        {
            std::ifstream in(m_path, std::ios::binary);

            if (!in)
            {
                spdlog::info("settings: {} not found, using the defaults", m_path.string());
                return false;
            }
            file = json::parse(in, nullptr, true, true);
        }
        catch (const std::exception& e)
        {
            spdlog::error("settings: {} can't be read ({}), using the defaults", m_path.string(), e.what());
            std::error_code ec;
            std::filesystem::copy_file(m_path, m_path.string() + ".bad", std::filesystem::copy_options::overwrite_existing, ec);
            return false;
        }
        const std::lock_guard<std::mutex> guard(m_mtx);

        if (!file.is_object())
        {
            return false;
        }
        for (auto it = file.begin(); it != file.end(); ++it)
        {
            if (m_defaults.contains(it.key()))
            {
                m_values[it.key()] = Merge(m_defaults[it.key()], it.value());
            }
            else
            {
                m_values[it.key()] = it.value();
            }
        }
        return true;
    }

    bool Settings::Save()
    {
        std::string text;
        {
            const std::lock_guard<std::mutex> guard(m_mtx);
            text = m_values.dump(2);
        }
        try
        {
            const auto tmp = std::filesystem::path(m_path).concat(L".tmp");
            {
                std::ofstream out(tmp, std::ios::binary | std::ios::trunc);
                out << text;
                out.flush();

                if (!out)
                {
                    throw std::runtime_error("write failed");
                }
            }
            if (!::MoveFileExW(tmp.c_str(), m_path.c_str(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH))
            {
                throw std::runtime_error("replace failed: " + std::to_string(::GetLastError()));
            }
            return true;
        }
        catch (const std::exception& e)
        {
            spdlog::error("settings: can't save {}: {}", m_path.string(), e.what());
            return false;
        }
    }

    json Settings::Get(const std::string& section) const
    {
        const std::lock_guard<std::mutex> guard(m_mtx);
        return m_values.contains(section) ? m_values.at(section) : json::object();
    }

    json Settings::GetAll() const
    {
        const std::lock_guard<std::mutex> guard(m_mtx);
        return m_values;
    }

    json Settings::Patch(const std::string& section, const json& patch)
    {
        json result;
        bool changed = false;
        {
            const std::lock_guard<std::mutex> guard(m_mtx);

            if (!m_defaults.contains(section))
            {
                throw std::invalid_argument("unknown settings section: " + section);
            }
            json merged = m_values[section];
            merged.merge_patch(patch);
            result = Merge(m_defaults[section], merged);
            changed = result != m_values[section];
            m_values[section] = result;
        }
        if (changed)
        {
            Save();
            Notify(section, result);
        }
        return result;
    }

    void Settings::SetRaw(const std::string& section, json value)
    {
        {
            const std::lock_guard<std::mutex> guard(m_mtx);

            if (m_values.contains(section) && m_values[section] == value)
            {
                return;
            }
            m_values[section] = value;
        }
        Save();
        Notify(section, value);
    }

    void Settings::Remove(const std::string& section)
    {
        {
            const std::lock_guard<std::mutex> guard(m_mtx);

            if (!m_values.contains(section))
            {
                return;
            }
            m_values.erase(section);
            m_defaults.erase(section);
        }
        Save();
    }

    void Settings::Subscribe(Listener listener)
    {
        const std::lock_guard<std::mutex> guard(m_mtx);
        m_listeners.push_back(std::move(listener));
    }

    void Settings::Notify(const std::string& section, const json& value)
    {
        std::vector<Listener> listeners;
        {
            const std::lock_guard<std::mutex> guard(m_mtx);
            listeners = m_listeners;
        }
        for (auto& listener : listeners)
        {
            try
            {
                listener(section, value);
            }
            catch (const std::exception& e)
            {
                spdlog::error("settings: listener of {} failed: {}", section, e.what());
            }
        }
    }
}
