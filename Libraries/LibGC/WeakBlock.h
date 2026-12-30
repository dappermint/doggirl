/*
 * Copyright (c) 2025, Andreas Kling <andreas@ladybird.org>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/BuiltinWrappers.h>
#include <AK/IntrusiveList.h>
#include <LibGC/Forward.h>
#include <LibGC/Weak.h>

namespace GC {

class GC_API WeakBlock {
public:
    static constexpr size_t BLOCK_SIZE = 16 * KiB;
    static constexpr size_t BITMAP_WORDS = 16;

    static WeakBlock* create();
    static void destroy(WeakBlock*);

    WeakImpl* allocate(Cell*);
    void deallocate(WeakImpl*);

    bool can_allocate() const { return m_freelist != nullptr; }
    bool is_empty() const { return m_allocated_count == 0; }
    bool has_referenced_impls() const;

    // Returns whether any of the block's impls are still in use.
    [[nodiscard]] bool sweep();

    // Points every weak pointer at the cell that its cell moved to, which forwarding_address returns, or null if the
    // cell did not move.
    template<typename Callback>
    void update_moved_cells(Callback forwarding_address)
    {
        if (m_allocated_count == 0)
            return;
        for (size_t word = 0; word < BITMAP_WORDS; ++word) {
            u64 bits = m_allocated_bitmap[word];
            while (bits != 0) {
                auto bit = static_cast<size_t>(count_trailing_zeroes(bits));
                bits &= bits - 1;
                auto& impl = m_impls[word * 64 + bit];
                if (!impl.ptr())
                    continue;
                if (auto* moved_to = forwarding_address(impl.ptr()))
                    impl.set_ptr({}, moved_to);
            }
        }
    }

private:
    WeakBlock();
    ~WeakBlock();

    IntrusiveListNode<WeakBlock> m_list_node;

public:
    using List = IntrusiveList<&WeakBlock::m_list_node>;

    WeakImpl* m_freelist { nullptr };

private:
    size_t m_allocated_count { 0 };
    u64 m_allocated_bitmap[BITMAP_WORDS] {};

public:
    static constexpr size_t IMPL_COUNT = (BLOCK_SIZE - sizeof(m_list_node) - sizeof(m_freelist) - sizeof(m_allocated_count) - sizeof(m_allocated_bitmap)) / sizeof(WeakImpl);
    WeakImpl m_impls[IMPL_COUNT];
};

static_assert(WeakBlock::IMPL_COUNT <= WeakBlock::BITMAP_WORDS * 64);
static_assert(sizeof(WeakBlock) <= WeakBlock::BLOCK_SIZE);

}
