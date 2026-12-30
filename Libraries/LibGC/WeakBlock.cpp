/*
 * Copyright (c) 2025, Andreas Kling <andreas@ladybird.org>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <LibCore/System.h>
#include <LibGC/BlockDescriptor.h>
#include <LibGC/Cell.h>
#include <LibGC/WeakBlock.h>

namespace GC {

constinit WeakImpl WeakImpl::the_null_weak_impl { WeakImpl::State::Null };

WeakBlock* WeakBlock::create()
{
    auto* block = MUST(Core::System::allocate_anonymous_memory(WeakBlock::BLOCK_SIZE, Core::System::MemoryTag::GarbageCollector));
    return new (block) WeakBlock;
}

void WeakBlock::destroy(WeakBlock* block)
{
    block->~WeakBlock();
    MUST(Core::System::release_address_space(block, WeakBlock::BLOCK_SIZE));
}

WeakBlock::WeakBlock()
{
    for (size_t i = 0; i < IMPL_COUNT; ++i) {
        m_impls[i].set_ptr({}, i + 1 < IMPL_COUNT ? &m_impls[i + 1] : nullptr);
        m_impls[i].set_state(WeakImpl::State::Freelist);
    }
    m_freelist = &m_impls[0];
}

WeakBlock::~WeakBlock() = default;

bool WeakBlock::has_referenced_impls() const
{
    if (m_allocated_count == 0)
        return false;
    for (size_t word = 0; word < BITMAP_WORDS; ++word) {
        u64 bits = m_allocated_bitmap[word];
        while (bits != 0) {
            auto bit = static_cast<size_t>(count_trailing_zeroes(bits));
            bits &= bits - 1;
            if (m_impls[word * 64 + bit].ref_count() != 0)
                return true;
        }
    }
    return false;
}

WeakImpl* WeakBlock::allocate(Cell* cell)
{
    auto* impl = m_freelist;
    if (!impl)
        return nullptr;
    VERIFY(impl->ref_count() == 0);
    auto index = static_cast<size_t>(impl - m_impls);
    VERIFY(index < IMPL_COUNT);
    m_freelist = impl->ptr() ? static_cast<WeakImpl*>(impl->ptr()) : nullptr;
    impl->set_ptr({}, cell);
    impl->set_state(WeakImpl::State::Allocated);
    m_allocated_bitmap[index / 64] |= 1ULL << (index % 64);
    ++m_allocated_count;
    return impl;
}

void WeakBlock::deallocate(WeakImpl* impl)
{
    VERIFY(impl->ref_count() == 0);
    auto index = static_cast<size_t>(impl - m_impls);
    VERIFY(index < IMPL_COUNT);
    VERIFY((m_allocated_bitmap[index / 64] & (1ULL << (index % 64))) != 0);
    VERIFY(m_allocated_count > 0);
    m_allocated_bitmap[index / 64] &= ~(1ULL << (index % 64));
    --m_allocated_count;
    impl->set_ptr({}, m_freelist);
    impl->set_state(WeakImpl::State::Freelist);
    m_freelist = impl;
}

bool WeakBlock::sweep()
{
    if (m_allocated_count == 0)
        return false;
    bool has_impls_in_use = false;
    for (size_t word = 0; word < BITMAP_WORDS; ++word) {
        u64 bits = m_allocated_bitmap[word];
        if (bits == 0)
            continue;
        u64 freed_mask = 0;
        size_t freed_count = 0;
        auto* word_impls = &m_impls[word * 64];
        while (bits != 0) {
            auto bit = static_cast<size_t>(count_trailing_zeroes(bits));
            bits &= bits - 1;
            auto& impl = word_impls[bit];
            if (impl.ref_count() == 0) {
                impl.set_ptr({}, m_freelist);
                impl.set_state(WeakImpl::State::Freelist);
                m_freelist = &impl;
                freed_mask |= 1ULL << bit;
                ++freed_count;
                continue;
            }
            if (auto* cell = static_cast<Cell*>(impl.ptr()); cell && !GC::is_marked(cell))
                impl.set_ptr({}, nullptr);
            has_impls_in_use = true;
        }
        if (freed_mask != 0) {
            m_allocated_bitmap[word] &= ~freed_mask;
            m_allocated_count -= freed_count;
        }
    }
    return has_impls_in_use;
}

}
