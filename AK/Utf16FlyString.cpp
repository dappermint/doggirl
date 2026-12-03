/*
 * Copyright (c) 2025, Tim Flynn <trflynn89@ladybird.org>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/Array.h>
#include <AK/HashTable.h>
#include <AK/Mutex.h>
#include <AK/Singleton.h>
#include <AK/Utf16FlyString.h>
#include <AK/kmalloc.h>

namespace AK {

struct Utf16FlyStringTableHashTraits : public Traits<Detail::Utf16StringData const*> {
    static u32 hash(Detail::Utf16StringData const* string) { return string->hash(); }
    static bool equals(Detail::Utf16StringData const* a, Detail::Utf16StringData const* b) { return *a == *b; }
    static constexpr bool may_have_slow_equality_check() { return true; }
};

struct Utf16FlyStringShard {
    // Interned data only removes itself once its destructor holds this mutex, so lookups must try_ref() entries, and
    // nothing may drop a string reference while holding it.
    Mutex mutex;
    HashTable<Detail::Utf16StringData const*, Utf16FlyStringTableHashTraits> strings;
};

#if defined(AK_OS_MACOS) && defined(AK_ARCH_AARCH64)
struct alignas(128) AlignedUtf16FlyStringShard : public Utf16FlyStringShard { };
#else
struct alignas(64) AlignedUtf16FlyStringShard : public Utf16FlyStringShard { };
#endif

struct Utf16FlyStringTable {
    AK_ALLOC_WITH_KMALLOC;

    static constexpr size_t shard_count = 64;

    static constexpr size_t shard_index(u32 hash)
    {
        return (hash >> 24) & (shard_count - 1);
    }

    Utf16FlyStringShard& shard_for(u32 hash) { return shards[shard_index(hash)]; }

    AlignedUtf16FlyStringShard shards[shard_count];
};

static Utf16FlyStringTable& utf16_fly_string_table()
{
    static Singleton<Utf16FlyStringTable> table;
    return *table;
}

namespace Detail {

void did_destroy_utf16_fly_string_data(Badge<Detail::Utf16StringData>, Detail::Utf16StringData const& data)
{
    auto const hash = data.hash();
    auto& shard = utf16_fly_string_table().shard_for(hash);
    MutexLocker locker { shard.mutex };

    // An equal string may have replaced this entry while the destructor waited for the mutex.
    auto it = shard.strings.find(hash, [&](auto const& entry) { return entry == &data; });
    if (it != shard.strings.end())
        shard.strings.remove(it);
}

}

template<typename ViewType, typename CreateFn>
Utf16FlyString Utf16FlyString::intern_with_matching_hash(ViewType const& string, CreateFn&& create_string)
{
    if (string.is_empty())
        return {};

    if constexpr (IsSame<ViewType, StringView>) {
        if (string.length() <= Detail::MAX_SHORT_STRING_BYTE_COUNT)
            return from_ascii_short_string_without_validation(string.characters_without_null_termination(), string.length());
    } else {
        if (string.length_in_code_units() <= Detail::MAX_SHORT_STRING_BYTE_COUNT && string.is_ascii())
            return Utf16FlyString { Detail::Utf16StringBase { Utf16String::from_utf16(string) } };
    }

    auto const hash = string.hash();
    auto& shard = utf16_fly_string_table().shard_for(hash);
    MutexLocker locker { shard.mutex };

    if (auto it = shard.strings.find(hash, [&](auto const& entry) { return *entry == string; }); it != shard.strings.end() && (*it)->try_ref())
        return Utf16FlyString { Detail::Utf16StringBase(adopt_ref(**it)) };

    Utf16String created = create_string(string);
    if (created.has_short_ascii_storage())
        return Utf16FlyString { Detail::Utf16StringBase { move(created) } };

    auto const* data = created.data({});
    data->set_precomputed_hash({}, hash);
    shard.strings.set(data);
    data->mark_as_fly_string({});
    return Utf16FlyString { Detail::Utf16StringBase { move(created) } };
}

Utf16FlyString Utf16FlyString::from_utf8(StringView string)
{
    if (string.is_ascii())
        return intern_with_matching_hash(string, [](StringView s) { return Utf16String::from_ascii_without_validation(s.bytes()); });
    return Utf16String::from_utf8(string);
}

Utf16FlyString Utf16FlyString::from_ascii_without_validation(StringView string)
{
    return intern_with_matching_hash(string, [](StringView s) { return Utf16String::from_ascii_without_validation(s.bytes()); });
}

Utf16FlyString Utf16FlyString::from_utf8_without_validation(StringView string)
{
    if (string.is_ascii())
        return intern_with_matching_hash(string, [](StringView s) { return Utf16String::from_ascii_without_validation(s.bytes()); });
    return Utf16String::from_utf8_without_validation(string);
}

Utf16FlyString Utf16FlyString::from_utf16(Utf16View const& string)
{
    return intern_with_matching_hash(string, [](Utf16View const& s) { return Utf16String::from_utf16(s); });
}

Utf16FlyString::Utf16FlyString(Utf16String const& string)
{
    if (string.has_short_ascii_storage()) {
        m_data = string;
        return;
    }

    auto const* data = string.data({});

    if (data->is_fly_string()) {
        m_data = string;
        return;
    }

    auto const hash = data->hash();
    auto& shard = utf16_fly_string_table().shard_for(hash);
    MutexLocker locker { shard.mutex };

    if (auto it = shard.strings.find(hash, [&](auto const& entry) { return *entry == *data; }); it != shard.strings.end() && (*it)->try_ref()) {
        m_data = Detail::Utf16StringBase(adopt_ref(**it));
        return;
    }

    // Replaces any equal entry that is waiting to be removed by its destructor.
    m_data = string;
    shard.strings.set(data);
    data->mark_as_fly_string({});
}

size_t Utf16FlyString::number_of_utf16_fly_strings()
{
    auto& table = utf16_fly_string_table();
    size_t count = 0;
    for (auto& shard : table.shards) {
        MutexLocker locker { shard.mutex };
        count += shard.strings.size();
    }
    return count;
}

}
