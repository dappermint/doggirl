/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/NeverDestroyed.h>
#include <AK/NumericLimits.h>
#include <AK/Random.h>
#include <LibWeb/HTML/Scripting/CompiledScriptCache.h>
#include <string.h>

namespace Web::HTML {

static constexpr size_t compiled_script_cache_size_limit = 128 * MiB;

static ALWAYS_INLINE u64 wymix(u64 a, u64 b)
{
    unsigned __int128 product = static_cast<unsigned __int128>(a) * b;
    return static_cast<u64>(product) ^ static_cast<u64>(product >> 64);
}

static ALWAYS_INLINE u64 read_u64_unaligned(u8 const* ptr)
{
    u64 value;
    memcpy(&value, ptr, sizeof(value));
    return value;
}

CompiledScriptFingerprint CompiledScriptFingerprint::of(Utf16String const& source_text)
{
    static Array<u64, 4> const secret = [] {
        Array<u64, 4> s;
        AK::fill_with_random({ s.data(), sizeof(s) });
        s[0] |= 1;
        s[1] |= 1;
        s[2] |= 1;
        s[3] |= 1;
        return s;
    }();

    // NB: The storage width is part of what is hashed, so the same text in another width only misses the cache.
    auto view = source_text.utf16_view();
    bool is_wide = !view.has_latin1_storage();
    u8 const* data = nullptr;
    size_t byte_len = 0;
    if (is_wide) {
        auto units = view.utf16_span();
        data = reinterpret_cast<u8 const*>(units.data());
        byte_len = units.size() * sizeof(char16_t);
    } else {
        auto bytes = view.latin1_span();
        data = bytes.data();
        byte_len = bytes.size();
    }

    u64 lane0 = secret[0] ^ (is_wide ? 0x9e3779b97f4a7c15ULL : 0ULL);
    u64 lane1 = secret[1] ^ static_cast<u64>(byte_len);
    u64 lane2 = secret[2];
    u64 lane3 = secret[3];

    u8 const* ptr = data;
    size_t remaining = byte_len;
    while (remaining >= 64) {
        lane0 = wymix(read_u64_unaligned(ptr) ^ secret[0], read_u64_unaligned(ptr + 8) ^ lane0);
        lane1 = wymix(read_u64_unaligned(ptr + 16) ^ secret[1], read_u64_unaligned(ptr + 24) ^ lane1);
        lane2 = wymix(read_u64_unaligned(ptr + 32) ^ secret[2], read_u64_unaligned(ptr + 40) ^ lane2);
        lane3 = wymix(read_u64_unaligned(ptr + 48) ^ secret[3], read_u64_unaligned(ptr + 56) ^ lane3);
        ptr += 64;
        remaining -= 64;
    }
    while (remaining >= 16) {
        lane0 = wymix(read_u64_unaligned(ptr) ^ secret[0], read_u64_unaligned(ptr + 8) ^ lane0);
        lane1 = wymix(read_u64_unaligned(ptr + 8) ^ secret[1], lane1);
        ptr += 16;
        remaining -= 16;
    }
    if (remaining >= 8) {
        lane2 = wymix(read_u64_unaligned(ptr) ^ secret[2], lane2);
        ptr += 8;
        remaining -= 8;
    }
    if (remaining > 0) {
        u64 tail = 0;
        memcpy(&tail, ptr, remaining);
        lane3 = wymix(tail ^ secret[3], lane3);
    }

    u64 mixed_even = lane0 ^ lane2;
    u64 mixed_odd = lane1 ^ lane3;
    u64 hash_low = wymix(mixed_even ^ static_cast<u64>(byte_len), mixed_odd ^ secret[0]);
    u64 hash_high = wymix(mixed_odd ^ (is_wide ? 0xbf58476d1ce4e5b9ULL : 0x94d049bb133111ebULL), hash_low ^ secret[3]);

    return CompiledScriptFingerprint {
        .hash_low = hash_low,
        .hash_high = hash_high,
        .length_in_code_units = source_text.length_in_code_units(),
        .is_wide = is_wide,
    };
}

CompiledScriptCache& CompiledScriptCache::the()
{
    static thread_local NeverDestroyed<CompiledScriptCache> cache;
    return *cache;
}

Optional<CompiledScriptCache::Hit> CompiledScriptCache::find(CompiledScriptCacheKey const& key, CompiledScriptFingerprint const& fingerprint)
{
    auto entry = m_entries.get(key);
    if (!entry.has_value() || entry->fingerprint != fingerprint)
        return {};

    entry->touch_serial = ++m_next_touch_serial;
    Hit hit { entry->program.clone(), nullptr };
    // NB: Loads of one script share one text, which LibJS parks for all of them at once.
    for (auto const& linked : entry->linked_source_codes) {
        if (auto source_code = linked.strong_ref()) {
            hit.source_code_to_share = move(source_code);
            break;
        }
    }

    // NB: Entries grow as their functions compile, which no store sees.
    evict_until_within_limit(key);
    return hit;
}

void CompiledScriptCache::store(CompiledScriptCacheKey key, CompiledScriptFingerprint const& fingerprint, JS::CompiledProgram const& program)
{
    if (auto entry = m_entries.take(key); entry.has_value())
        release(*entry);

    // NB: Do not pin multi-megabyte bundles in the cache; their top-level ExecutableData and precompiled IIFE bytecode
    //     would otherwise stay alive even after the page finishes executing them and code flushing runs.
    if (program.memory_size() > compiled_script_cache_size_limit)
        return;

    program.set_retains_compiled_functions(true);
    m_entries.set(key, Entry { fingerprint, program.clone(), ++m_next_touch_serial, {} });
    evict_until_within_limit(key);
}

void CompiledScriptCache::note_linked(CompiledScriptCacheKey const& key, JS::SourceCode const& source_code)
{
    auto entry = m_entries.get(key);
    if (!entry.has_value())
        return;
    entry->linked_source_codes.remove_all_matching([](auto const& linked) { return !linked.is_alive(); });
    entry->linked_source_codes.append(JS::WeakSourceCode { source_code });
    // NB: The entry was just linked, so it is never the one to go here, however much it has grown.
    evict_until_within_limit(key);
}

void CompiledScriptCache::clear()
{
    for (auto& it : m_entries)
        release(it.value);
    m_entries.clear();
}

void CompiledScriptCache::release(Entry& entry)
{
    // NB: Realms that still run the program have no use for keeping the functions they compile from here on.
    entry.program.set_retains_compiled_functions(false);
}

bool CompiledScriptCache::is_linked(Entry& entry)
{
    entry.linked_source_codes.remove_all_matching([](auto const& linked) { return !linked.is_alive(); });
    return !entry.linked_source_codes.is_empty();
}

void CompiledScriptCache::evict_until_within_limit(Optional<CompiledScriptCacheKey const&> about_to_be_linked)
{
    auto can_evict = [&](auto const& it) {
        return !about_to_be_linked.has_value() || it.key != *about_to_be_linked;
    };

    size_t size = 0;
    for (auto const& it : m_entries) {
        if (can_evict(it))
            size += it.value.program.memory_size();
    }

    while (size > compiled_script_cache_size_limit) {
        Optional<CompiledScriptCacheKey const&> victim_key;
        bool victim_is_linked = true;
        u64 victim_serial = NumericLimits<u64>::max();
        for (auto& it : m_entries) {
            if (!can_evict(it))
                continue;
            auto linked = is_linked(it.value);
            // NB: Prefer evicting unlinked entries first, then oldest linked entries so total retained bytecode stays
            //     bounded.
            if (victim_key.has_value() && linked != victim_is_linked) {
                if (linked)
                    continue;
            } else if (it.value.touch_serial >= victim_serial) {
                continue;
            }
            victim_key = it.key;
            victim_is_linked = linked;
            victim_serial = it.value.touch_serial;
        }
        if (!victim_key.has_value())
            break;

        auto entry = m_entries.take(*victim_key);
        size -= entry->program.memory_size();
        release(*entry);
    }
}

}
