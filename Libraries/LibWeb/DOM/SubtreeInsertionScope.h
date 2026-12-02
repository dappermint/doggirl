/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Noncopyable.h>
#include <AK/Optional.h>
#include <AK/Vector.h>
#include <LibGC/Ptr.h>
#include <LibGC/RootVector.h>
#include <LibWeb/Forward.h>

namespace Web::DOM {

class SubtreeInsertionScope {
    AK_MAKE_NONCOPYABLE(SubtreeInsertionScope);
    AK_MAKE_NONMOVABLE(SubtreeInsertionScope);

public:
    explicit SubtreeInsertionScope(Node& parent, Node* subtree_root = nullptr, bool subtree_arrival_recorded_without_waiting_children = false);
    ~SubtreeInsertionScope();

    Node& parent() const { return m_parent; }
    bool subtree_arrival_recorded_without_waiting_children() const
    {
        return m_subtree_arrival_recorded_without_waiting_children && m_subtree_root;
    }
    Node const* subtree_root() const { return m_subtree_root.ptr(); }
    ReadonlySpan<GC::Ref<Element>> inclusive_fieldset_ancestors_of_parent();

private:
    GC::Ref<Node> m_parent;
    GC::Ref<Document> m_document;
    GC::Ptr<Node> m_subtree_root;
    SubtreeInsertionScope* m_enclosing_scope { nullptr };
    Optional<GC::RootVector<GC::Ref<Element>>> m_inclusive_fieldset_ancestors_of_parent;
    bool m_subtree_arrival_recorded_without_waiting_children { false };
    bool m_has_collected_inclusive_fieldset_ancestors_of_parent { false };
};

}
