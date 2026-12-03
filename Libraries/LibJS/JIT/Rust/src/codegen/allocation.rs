/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Allocation in JIT code, per the allocation contract (see
//! `ObjectAllocationInfo`): a cell from the size class's local free list or
//! its never-allocated cells, entirely inline, and a call of the runtime out
//! of line when there is no local free cell or the heap wants to collect
//! garbage.

use ak::ZoneVec;

use super::Codegen;
use super::RegisterList;
use super::call::ConstantField;
use super::call::Field;
use super::slow_path_calls::slow_path_saved_registers;
use crate::CompileFailure;
use crate::asm::Address;
use crate::asm::Condition;
use crate::asm::Gpr;
use crate::asm::Label;
use crate::asm::PortableMacroAssembler;
use crate::ir::BlockId;
use crate::ir::Graph;
use crate::ir::NodeId;
use crate::ir::Op;
use crate::ir::value;
use crate::relocation::CompressedCell;
use crate::snapshot::CellId;
use crate::snapshot::CellSlot;
use crate::snapshot::CellSlotHolds;
use crate::snapshot::SampleSlot;

/// The runtime call that allocates what an allocation node allocates.
#[derive(Clone, Copy)]
pub(super) enum AllocationCall {
    /// `ObjectAllocationInfo::slow_path` with the shape and the properties
    /// to make room for.
    Object(CellId, u32),
    /// `ArrayAllocationInfo::slow_path` with the element count.
    Array(u32),
    /// `FunctionAllocationInfo::slow_path` with the sample slot and
    /// the environments in the node's inputs.
    Function(SampleSlot),
    /// `RuntimeInfo::create_lexical_environment` with the parent in the
    /// node's input, the environment shape cache and the capacity.
    Environment(u32, u32),
    /// `RopeAllocationInfo::slow_path` with the strings in the node's
    /// inputs.
    Rope,
}

/// The out of line part of an allocation: the runtime call.
pub(super) struct DeferredAllocation<'a> {
    node: NodeId,
    call: AllocationCall,
    entry: Label,
    resume: Label,
    /// Constants the fast path stores into the new object's inline named
    /// properties for `InitializeNamed` nodes, which emit nothing then, as
    /// (byte offset in the cell, value).
    constant_fields: &'a [(u32, u64)],
}

impl<M: PortableMacroAssembler> Codegen<'_, '_, M> {
    /// `dst` = the value with tag `tag` of the cell pointer `src`, which is
    /// `src` with what the two differ in flipped: cells are in the heap
    /// region, which is aligned to its size, so a cell pointer is the
    /// region's base or its offset, and the value is the tag or the offset.
    /// NB: Flipping a value would keep any bits between its offset and its
    ///     tag, which a forged value may have set, so values are only ever
    ///     decoded with `emit_unbox_cell()`, which masks them.
    pub(super) fn box_cell_with_tag(&mut self, dst: Gpr, src: Gpr, tag: u16) {
        if let Some(heap_base) = self.pinned.heap_base {
            self.masm.sub64(dst, src, heap_base);
            self.masm.insert_high16(dst, tag);
            return;
        }
        let difference = (u64::from(tag) << value::TAG_SHIFT) | self.runtime.heap_region_base;
        if dst == src {
            self.masm.xor64_imm(dst, src, difference);
        } else {
            self.masm.move_imm64(dst, difference);
            self.masm.xor64(dst, dst, src);
        }
    }

    /// `dst = the object value of the cell pointer in dst`.
    pub(super) fn box_object(&mut self, dst: Gpr) {
        self.box_cell_with_tag(dst, dst, value::OBJECT_TAG);
    }

    /// `dst = the cell value of the cell pointer src`, for cells that are no
    /// objects, like environments.
    pub(super) fn box_cell(&mut self, dst: Gpr, src: Gpr) {
        self.masm.and64_imm(dst, src, self.runtime.heap_region_offset_mask);
        self.masm.or64_imm(dst, dst, self.runtime.shifted_is_cell_pattern);
    }

    /// The entry and resume labels of the out-of-line call that allocates
    /// for `node` where its inline allocation cannot (see
    /// `emit_deferred_allocations()`).
    pub(super) fn defer_allocation(&mut self, node: NodeId, call: AllocationCall) -> (Label, Label) {
        let entry = self.masm.new_label();
        let resume = self.masm.new_label();
        self.deferred_allocations.push(DeferredAllocation {
            node,
            call,
            entry,
            resume,
            constant_fields: &[],
        });
        (entry, resume)
    }

    pub(super) fn emit_allocate_object(
        &mut self,
        node: NodeId,
        shape: CellId,
        reserve: u32,
    ) -> Result<(), CompileFailure> {
        let info = &self.runtime.object_allocation;
        let (entry, resume) = self.defer_allocation(node, AllocationCall::Object(shape, reserve));
        // NB: The fallback to the runtime call takes no temps, but the lowering declares them for the fast path.
        let next = self.temp(node, 1);
        // NB: The cell's fields up to the inline storage come from the
        //     template, patched with the shape and the inline capacity.
        let template_bytes = 8 * info.template.len() as u64;
        let fields_fit = u64::from(info.plain_inline_storage_offset) <= template_bytes
            && info.plain_inline_storage_offset.is_multiple_of(8)
            && info.named_properties_offset.is_multiple_of(8)
            && info.shape_offset + 4 <= info.plain_inline_storage_offset
            && info.inline_capacity_offset < info.plain_inline_storage_offset;
        let size_class = info
            .size_class_for(self.snapshot, reserve)
            .copied()
            .filter(|_| fields_fit);
        let Some(size_class) = size_class else {
            self.masm.jump(entry);
            self.masm.bind(resume);
            return Ok(());
        };

        let cell = self.output(node);
        let info = self.runtime.object_allocation;
        let at = |base: Gpr, offset: u32| Address::new(base, offset as i32);

        self.emit_pop_free_list(size_class.allocator, cell, next, size_class.cell_size, entry);

        // The template, with the shape, the inline capacity and every inline
        // value undefined. The pointer to the inline storage is stored last.
        let inline_capacity = u8::try_from(size_class.inline_capacity).map_err(|_| CompileFailure::CodeGeneration)?;
        let mut fields = self.spare_fields.take();
        fields.clear();
        let words = info.plain_inline_storage_offset as usize / 8;
        fields.extend(
            (0u32..)
                .zip(&self.snapshot[info.template][..words])
                .map(|(index, word)| (8 * index, 8, Field::Bits(*word))),
        );
        set_field_bytes(&mut fields, info.inline_capacity_offset as usize, &[inline_capacity]);
        fields.retain(|(offset, _, _)| *offset != info.named_properties_offset);
        hold_image_slots(&mut fields, &self.snapshot[info.template_slots])?;
        set_compressed_cell(&mut fields, info.shape_offset, shape.compressed())?;
        // NB: Of several initializations of a property, the last one wins.
        //     If it is a constant, the allocation stores it, and none of
        //     them runs; otherwise they all run.
        let initialized = initializations_without_gc(self.graph, self.block, node);
        self.inline_initializations
            .extend(initialized.clone().map(|(_, initialization, _)| initialization));
        let last_initialization = |index: u32| initialized.clone().rev().find(|(offset, _, _)| *offset == index);
        for index in 0..size_class.inline_capacity {
            let value = match last_initialization(index) {
                // NB: Stored right after allocating, before anything could
                //     look at the object.
                Some((_, _, None)) => continue,
                Some((_, _, Some(bits))) => bits,
                None => value::UNDEFINED,
            };
            fields.push((info.plain_inline_storage_offset + 8 * index, 8, Field::Value(value)));
        }
        let is_absorbed = |offset: u32| matches!(last_initialization(offset), Some((_, _, Some(_))));
        self.absorbed_initializations.extend(
            initialized
                .clone()
                .filter(|(offset, _, _)| is_absorbed(*offset))
                .map(|(_, initialization, _)| initialization),
        );
        let constant_fields =
            self.work
                .alloc_slice_from_iter(initialized.clone().filter_map(|(offset, initialization, _)| {
                    let (_, last, bits) = last_initialization(offset)?;
                    (last == initialization).then_some((info.plain_inline_storage_offset + 8 * offset, bits?))
                }));
        self.deferred_allocations
            .last_mut()
            .expect("the allocation's slow path was deferred")
            .constant_fields = constant_fields;
        self.emit_constant_fields(cell, next, &mut fields)?;
        self.spare_fields = fields;
        self.masm
            .load_effective_address(next, &at(cell, info.plain_inline_storage_offset));
        self.masm.store64(&at(cell, info.named_properties_offset), next);
        self.box_object(cell);
        self.masm.bind(resume);
        Ok(())
    }

    /// Calls the runtime for every allocation node that did not allocate
    /// inline, saving the registers the call clobbers.
    pub(super) fn emit_deferred_allocations(&mut self) {
        for allocation in self.deferred_allocations.take() {
            self.annotate(super::CodeAnnotation::Deferred(allocation.node));
            let output = self.output(allocation.node);
            self.masm.bind(allocation.entry);
            let saved = slow_path_saved_registers::<M>()
                .without(output)
                .iter()
                .collect::<RegisterList<_>>();
            self.emit_save_registers(&saved);
            let arguments = M::ARGUMENT_GPRS;
            match allocation.call {
                AllocationCall::Object(shape, reserve) => {
                    self.masm.move64(arguments[0], self.pinned.vm);
                    self.move_cell(arguments[1], shape);
                    self.masm.move_imm32(arguments[2], reserve);
                    self.masm.call_absolute(self.runtime.object_allocation.slow_path);
                }
                AllocationCall::Array(count) => {
                    self.masm.move64(arguments[0], self.pinned.vm);
                    self.masm.move_imm32(arguments[1], count);
                    self.masm.call_absolute(self.runtime.array_allocation.slow_path);
                }
                AllocationCall::Function(sample_slot) => {
                    // NB: The inputs may be in any argument register but
                    //     the first two.
                    let scratch = self.pinned.scratch;
                    self.masm.move64(scratch, self.input(allocation.node, 1));
                    self.masm.move64(arguments[2], self.input(allocation.node, 0));
                    self.masm.move64(arguments[3], scratch);
                    self.masm.move64(arguments[0], self.pinned.vm);
                    // NB: The slot is not a cell, and stays where it is.
                    self.masm.move_imm64(arguments[1], sample_slot.0);
                    self.masm.call_absolute(self.runtime.function_allocation.slow_path);
                }
                AllocationCall::Environment(shape_cache, capacity) => {
                    let parent = self.input(allocation.node, 0);
                    let scratch = self.pinned.scratch;
                    self.emit_unbox_cell(scratch, parent);
                    self.masm.move64(arguments[1], scratch);
                    self.masm.move64(arguments[0], self.pinned.vm);
                    // NB: The executable is the running frame's, as the code does not embed it, and collections
                    //     move it.
                    let running = self.frame_field(self.runtime.offsets.execution_context_executable);
                    self.masm.load64(arguments[2], &running);
                    self.masm.move_imm32(arguments[3], shape_cache);
                    self.masm.move_imm32(arguments[4], capacity);
                    self.masm.call_absolute(self.runtime.create_lexical_environment);
                }
                AllocationCall::Rope => {
                    // NB: Each input is read before the argument register
                    //     that may hold it is written.
                    let scratch = self.pinned.scratch;
                    self.emit_unbox_cell(scratch, self.input(allocation.node, 1));
                    self.emit_unbox_cell(arguments[1], self.input(allocation.node, 0));
                    self.masm.move64(arguments[2], scratch);
                    self.masm.move64(arguments[0], self.pinned.vm);
                    self.masm.call_absolute(self.runtime.rope_allocation.slow_path);
                }
            }
            for (offset, bits) in allocation.constant_fields {
                self.store_value(&Address::new(M::RETURN_GPRS[0], *offset as i32), *bits);
            }
            self.masm.move64(output, M::RETURN_GPRS[0]);
            match allocation.call {
                AllocationCall::Environment(..) => self.box_cell(output, output),
                AllocationCall::Rope => self.box_cell_with_tag(output, output, value::STRING_TAG),
                _ => self.box_object(output),
            }
            self.emit_restore_registers(&saved, None);
            self.masm.jump(allocation.resume);
        }
    }

    /// Stores into a named property of an object being initialized, which
    /// is a plain data property (see `Op::InitializeNamed`).
    pub(super) fn emit_initialize_named(&mut self, node: NodeId, offset: u32) -> Result<(), CompileFailure> {
        let storage = self.temp(node, 0);
        // NB: The allocation stored constants already.
        if self.absorbed_initializations.contains(&node) {
            return Ok(());
        }
        let object = self.input(node, 0);
        // NB: Objects allocated in a size class keep their properties inline, until their first indexed property. A
        //     computed key of the literal can give them one, but only further down than right after the allocation.
        let inline_storage = self.inline_initializations.contains(&node);
        self.emit_unbox_cell(storage, object);
        let slot = if inline_storage {
            let offset = u64::from(self.runtime.object_allocation.plain_inline_storage_offset) + 8 * u64::from(offset);
            Address::new(storage, super::checked_i32(offset)?)
        } else {
            let storage_field = Address::new(storage, self.runtime.offsets.object_named_properties as i32);
            self.masm.load64(storage, &storage_field);
            self.named_property_address(storage, offset)?
        };
        self.masm.store64(&slot, self.input(node, 1));
        Ok(())
    }

    /// Takes a cell from `allocator`'s local bump run into `cell`, or branches to `slow` if exhausted.
    /// `cell_size` avoids loading the size field from the allocator when known at compile time. Clobbers `temp` and `scratch`.
    pub(super) fn emit_pop_free_list(&mut self, allocator: u64, cell: Gpr, temp: Gpr, cell_size: u32, slow: Label) {
        let scratch = self.pinned.scratch;
        self.masm.move_imm64(scratch, allocator);
        self.emit_pop_free_list_of(scratch, cell, temp, Some(cell_size), slow);
    }

    /// Loads `[cursor, end)` from the bump allocator in `allocator` into `(cell, temp)`.
    fn emit_load_cursor_and_end(&mut self, allocator: Gpr, cell: Gpr, temp: Gpr) {
        let info = &self.runtime.object_allocation;
        let cursor = Address::new(allocator, info.local_cursor_offset as i32);
        if info.local_end_offset == info.local_cursor_offset + 8 {
            // AArch64 encodes adjacent `cursor` + `end` as a single `ldp` pair load.
            self.masm.load_pair64(cell, temp, &cursor);
        } else {
            self.masm.load64(cell, &cursor);
            self.masm
                .load64(temp, &Address::new(allocator, info.local_end_offset as i32));
        }
    }

    /// Takes a cell from the bump allocator in `allocator` into `cell`, or branches to `slow` if exhausted.
    /// `allocator`, `cell`, and `temp` must be distinct registers. Clobbers `temp`.
    pub(super) fn emit_pop_free_list_of(
        &mut self,
        allocator: Gpr,
        cell: Gpr,
        temp: Gpr,
        cell_size: Option<u32>,
        slow: Label,
    ) {
        debug_assert!(cell != temp && cell != allocator && temp != allocator);
        let info = &self.runtime.object_allocation;
        let cursor = Address::new(allocator, info.local_cursor_offset as i32);
        self.emit_load_cursor_and_end(allocator, cell, temp);
        self.masm.branch64(Condition::AboveOrEqual, cell, temp, slow);
        match cell_size {
            Some(size) => self.masm.add64_imm(temp, cell, i64::from(size)),
            None => {
                self.masm
                    .load64(temp, &Address::new(allocator, info.local_cell_size_offset as i32));
                self.masm.add64(temp, cell, temp);
            }
        }
        self.masm.store64(&cursor, temp);
    }

    /// The array of `count` packed elements, all undefined (see
    /// `ArrayAllocationInfo`).
    pub(super) fn emit_allocate_array(&mut self, node: NodeId, count: u32) -> Result<(), CompileFailure> {
        // Larger arrays are rare, and filling their storage takes longer
        // than the runtime call.
        const MAX_INLINE_ELEMENTS: u32 = 64;
        let info = self.runtime.array_allocation;
        let (entry, resume) = self.defer_allocation(node, AllocationCall::Array(count));
        // NB: The fallback to the runtime call takes no temps, but the lowering declares them for the fast path.
        let (storage, temp) = (self.temp(node, 0), self.temp(node, 1));
        let storage_size_class = self.snapshot[info.storage_size_classes]
            .iter()
            .find(|size_class| size_class.capacity >= count)
            .copied();
        let objects = self.runtime.object_allocation;
        let layout = self.runtime.layout;
        let template_bytes = 8 * info.template.len() as u64;
        let array_fields = [
            objects.named_properties_offset,
            layout.object_indexed_elements,
            layout.object_indexed_storage_kind,
            layout.object_indexed_array_like_size,
        ];
        let fits = info.allocator != 0
            && count <= MAX_INLINE_ELEMENTS
            && (count == 0 || storage_size_class.is_some())
            && template_bytes <= u64::from(info.cell_size)
            && array_fields
                .iter()
                .all(|offset| u64::from(*offset) + 8 <= template_bytes)
            && objects.named_properties_offset.is_multiple_of(8)
            && layout.object_indexed_elements.is_multiple_of(8)
            && info.storage_values_offset as usize == 8 * info.storage_template.len()
            && info.storage_capacity_offset + 4 <= info.storage_values_offset;
        if !fits {
            self.masm.jump(entry);
            self.masm.bind(resume);
            return Ok(());
        }

        let array = self.output(node);
        let scratch = self.pinned.scratch;
        let at = |base: Gpr, offset: u32| Address::new(base, offset as i32);

        // NB: Both allocators must have a free cell in their bump run before either cursor advances.
        let storage_size_class = storage_size_class.filter(|_| count != 0);
        if let Some(size_class) = storage_size_class {
            debug_assert!(
                array != storage
                    && array != temp
                    && storage != temp
                    && array != scratch
                    && storage != scratch
                    && temp != scratch
            );
            let cursor = Address::new(scratch, objects.local_cursor_offset as i32);
            self.masm.move_imm64(scratch, info.allocator);
            self.emit_load_cursor_and_end(scratch, array, temp);
            self.masm.branch64(Condition::AboveOrEqual, array, temp, entry);

            self.masm.move_imm64(scratch, size_class.allocator);
            self.emit_load_cursor_and_end(scratch, storage, temp);
            self.masm.branch64(Condition::AboveOrEqual, storage, temp, entry);

            // Advance the storage allocator first while `scratch` already holds its address.
            self.masm
                .add64_imm(temp, storage, i64::from(size_class.cell_size));
            self.masm.store64(&cursor, temp);

            self.masm.move_imm64(scratch, info.allocator);
            self.masm.add64_imm(temp, array, i64::from(info.cell_size));
            self.masm.store64(&cursor, temp);
        } else {
            self.emit_pop_free_list(info.allocator, array, temp, info.cell_size, entry);
        }

        // The array, with its packed elements if it has any.
        let mut fields = self.spare_fields.take();
        fields.clear();
        fields.extend(
            (0u32..)
                .zip(&self.snapshot[info.template])
                .map(|(index, word)| (8 * index, 8, Field::Bits(*word))),
        );
        if count != 0 {
            set_field_bytes(
                &mut fields,
                layout.object_indexed_storage_kind as usize,
                &[layout.indexed_storage_kind_packed],
            );
            set_field_bytes(
                &mut fields,
                layout.object_indexed_array_like_size as usize,
                &count.to_le_bytes(),
            );
        }
        fields.retain(|(offset, _, _)| {
            *offset != objects.named_properties_offset && (count == 0 || *offset != layout.object_indexed_elements)
        });
        hold_image_slots(&mut fields, &self.snapshot[info.template_slots])?;
        self.emit_constant_fields(array, temp, &mut fields)?;
        self.masm
            .load_effective_address(temp, &at(array, objects.inline_storage_offset));
        self.masm.store64(&at(array, objects.named_properties_offset), temp);

        if let Some(size_class) = storage_size_class {
            fields.clear();
            // NB: The header of value storage holds no cells.
            fields.extend(
                (0u32..)
                    .zip(&self.snapshot[info.storage_template])
                    .map(|(index, word)| (8 * index, 8, Field::Bits(*word))),
            );
            for index in 0..size_class.capacity {
                let element = if index < count { value::UNDEFINED } else { value::EMPTY };
                fields.push((info.storage_values_offset + 8 * index, 8, Field::Value(element)));
            }
            self.emit_constant_fields(storage, temp, &mut fields)?;
            self.masm.move_imm32(temp, size_class.capacity);
            self.masm.store32(&at(storage, info.storage_capacity_offset), temp);
            self.masm
                .load_effective_address(temp, &at(storage, info.storage_values_offset));
            self.masm.store64(&at(array, layout.object_indexed_elements), temp);
        }
        self.spare_fields = fields;
        self.box_object(array);
        self.masm.bind(resume);
        Ok(())
    }

    /// Stores into an element of an array being initialized (see
    /// `Op::InitializeElement`).
    pub(super) fn emit_initialize_element(&mut self, node: NodeId, index: u32) -> Result<(), CompileFailure> {
        let elements = self.temp(node, 0);
        let slot = self.named_property_address(elements, index)?;
        self.emit_unbox_cell(elements, self.input(node, 0));
        let elements_field = Address::new(elements, self.runtime.layout.object_indexed_elements as i32);
        self.masm.load64(elements, &elements_field);
        self.masm.store64(&slot, self.input(node, 1));
        Ok(())
    }

    /// A lexical environment of the compiled function's
    /// `CreateLexicalEnvironment` with environment shape cache `shape_cache`
    /// (see `LexicalEnvironmentTemplateSnapshot`).
    pub(super) fn emit_allocate_environment(
        &mut self,
        node: NodeId,
        shape_cache: u32,
        capacity: u32,
    ) -> Result<(), CompileFailure> {
        let template = self.snapshot[self.snapshot.executables[0].lexical_environment_templates]
            .get(shape_cache as usize)
            .copied()
            .flatten()
            .ok_or(CompileFailure::CodeGeneration)?;
        let (entry, resume) = self.defer_allocation(node, AllocationCall::Environment(shape_cache, capacity));
        // NB: The fallback to the runtime call takes no temps, but the lowering declares them for the fast path.
        let (environment, temp) = (self.temp(node, 0), self.temp(node, 1));
        let template_bytes = 8 * template.words.len() as u64;
        let stored = [(template.binding_values_offset, 8), (template.outer_offset, 4)];
        let fits = template.allocator != 0
            && template_bytes <= u64::from(template.cell_size)
            && stored_fields_fit(&stored, template_bytes);
        if !fits {
            self.masm.jump(entry);
            self.masm.bind(resume);
            return Ok(());
        }

        // NB: The output may be in the register of the input.
        let output = self.output(node);
        let parent = self.input(node, 0);
        let at = |base: Gpr, offset: u32| Address::new(base, offset as i32);

        self.emit_pop_free_list(template.allocator, environment, temp, template.cell_size, entry);

        let mut fields = self.spare_fields.take();
        template_fields(
            &self.snapshot[template.words],
            &self.snapshot[template.slots],
            &stored,
            &mut fields,
        )?;
        self.emit_constant_fields(environment, temp, &mut fields)?;
        self.spare_fields = fields;
        if template.inline_binding_values {
            self.masm
                .load_effective_address(temp, &Address::new(environment, super::checked_i32(template_bytes)?));
            self.masm
                .store64(&at(environment, template.binding_values_offset), temp);
        } else {
            self.masm
                .store_imm64(&at(environment, template.binding_values_offset), 0);
        }
        // NB: A cell value has the cell's offset into the heap region below its tag, so its low 32 bits shifted like
        //     a cell pointer are the cell's compressed pointer.
        self.emit_store_compressed_cell(&at(environment, template.outer_offset), parent, temp);
        self.masm.move64(output, environment);
        self.box_cell(output, output);
        self.masm.bind(resume);
        Ok(())
    }

    /// A closure of the compiled function's `NewFunction` of
    /// `shared_function_data_index` (see `FunctionAllocationInfo`).
    pub(super) fn emit_allocate_function(
        &mut self,
        node: NodeId,
        executable: u32,
        shared_function_data_index: u32,
    ) -> Result<(), CompileFailure> {
        let info = self.runtime.function_allocation;
        let closure_templates = self
            .snapshot
            .executables
            .get(executable as usize)
            .ok_or(CompileFailure::CodeGeneration)?
            .closure_templates;
        let closure = self.snapshot[closure_templates]
            .get(shared_function_data_index as usize)
            .copied()
            .flatten()
            .ok_or(CompileFailure::CodeGeneration)?;
        let (entry, resume) = self.defer_allocation(node, AllocationCall::Function(closure.sample_slot));
        // NB: The fallback to the runtime call takes no temps, but the lowering declares them for the fast path.
        let (function, temp) = (self.temp(node, 0), self.temp(node, 1));
        let objects = self.runtime.object_allocation;
        let offsets = self.runtime.offsets;
        let stored = [
            (objects.named_properties_offset, 8),
            (offsets.ecmascript_function_environment, 4),
        ];
        let template_bytes = 8 * closure.words.len() as u64;
        let fits = info.allocator != 0
            && template_bytes <= u64::from(info.cell_size)
            && stored_fields_fit(&stored, template_bytes);
        if !fits {
            self.masm.jump(entry);
            self.masm.bind(resume);
            return Ok(());
        }

        // NB: The output may be in the register of an input.
        let output = self.output(node);
        let (environment, private_environment) = (self.input(node, 0), self.input(node, 1));
        let at = |base: Gpr, offset: u32| Address::new(base, offset as i32);

        // NB: Functions with a private environment have rare data, unlike the template.
        self.masm
            .branch_test64(Condition::NonZero, private_environment, u64::MAX, entry);
        self.emit_pop_free_list(info.allocator, function, temp, info.cell_size, entry);

        let mut fields = self.spare_fields.take();
        template_fields(
            &self.snapshot[closure.words],
            &self.snapshot[closure.slots],
            &stored,
            &mut fields,
        )?;
        self.emit_constant_fields(function, temp, &mut fields)?;
        self.spare_fields = fields;
        self.masm
            .load_effective_address(temp, &at(function, objects.inline_storage_offset));
        self.masm.store64(&at(function, objects.named_properties_offset), temp);
        self.emit_store_compressed_cell(
            &at(function, offsets.ecmascript_function_environment),
            environment,
            temp,
        );
        self.box_cell_with_tag(output, function, value::OBJECT_TAG);
        self.masm.bind(resume);
        Ok(())
    }
}

/// The `InitializeNamed` nodes right after the `AllocateObject` `node` in
/// `block`, before anything that could collect garbage or look at the object
/// (a call, an allocation or an exit): their offsets, and their values if
/// they are constants.
fn initializations_without_gc<'g>(
    graph: &'g Graph<'g>,
    block: BlockId,
    node: NodeId,
) -> impl DoubleEndedIterator<Item = (u32, NodeId, Option<u64>)> + Clone + 'g {
    let body = &graph.block(block).body;
    let position = body
        .iter()
        .position(|id| *id == node)
        .expect("the node is in the block");
    let initialization = move |id: NodeId| {
        let next = graph.node(id);
        match next.op {
            Op::InitializeNamed { offset } if next.inputs[0] == node => {
                Some((offset, id, graph.constant_value(next.inputs[1])))
            }
            _ => None,
        }
    };
    let rest = &body[position + 1..];
    let end = rest
        .iter()
        .position(|id| {
            let properties = graph.node(*id).op.properties();
            initialization(*id).is_none()
                && (properties.is_call
                    || properties.allocates
                    || graph.node(*id).op.can_eager_exit()
                    || properties.can_lazy_exit)
        })
        .unwrap_or(rest.len());
    rest[..end].iter().filter_map(move |id| initialization(*id))
}

/// Writes `bytes` at byte `offset` of the cell whose words `fields` hold, one
/// field of 8 bytes of plain bits for each word from the first on.
fn set_field_bytes(fields: &mut [ConstantField], offset: usize, bytes: &[u8]) {
    for (index, byte) in bytes.iter().enumerate() {
        let at = offset + index;
        let shift = 8 * (at % 8);
        let Field::Bits(word) = &mut fields[at / 8].2 else {
            unreachable!("the fields are plain bits until hold_image_slots() says what they hold");
        };
        *word = (*word & !(0xff << shift)) | (u64::from(*byte) << shift);
    }
}

/// Makes `cell` the value of the field at `offset`, which must be one the slots of the image say holds a compressed
/// cell (see `hold_image_slots()`).
fn set_compressed_cell(fields: &mut [ConstantField], offset: u32, cell: CompressedCell) -> Result<(), CompileFailure> {
    match fields.iter_mut().find(|(field_offset, _, _)| *field_offset == offset) {
        Some((_, 4, field @ Field::CompressedCell(_))) => {
            *field = Field::CompressedCell(cell);
            Ok(())
        }
        _ => Err(CompileFailure::CodeGeneration),
    }
}

/// Whether the fields at `stored` (offsets and sizes of 4 or 8 bytes), which
/// allocation stores itself, are aligned to their sizes and within the first
/// `template_bytes` bytes of a cell.
pub(super) fn stored_fields_fit(stored: &[(u32, u32)], template_bytes: u64) -> bool {
    stored.iter().all(|&(offset, size)| {
        matches!(size, 4 | 8) && offset.is_multiple_of(size) && u64::from(offset) + u64::from(size) <= template_bytes
    })
}

/// Makes `fields` the constant fields of a cell image `words` with the slots
/// `slots` without the fields at `stored` (see `stored_fields_fit()`): whole
/// words, and the halves of the words that share theirs with a 4-byte stored
/// field, which say what they hold (see `hold_image_slots()`).
pub(super) fn template_fields(
    words: &[u64],
    slots: &[CellSlot],
    stored: &[(u32, u32)],
    fields: &mut ZoneVec<'_, ConstantField>,
) -> Result<(), CompileFailure> {
    let is_stored = |offset: u32, size: u32| {
        stored
            .iter()
            .any(|&(start, length)| start < offset + size && offset < start + length)
    };
    fields.clear();
    for (offset, word) in (0u32..).step_by(8).zip(words) {
        if !is_stored(offset, 8) {
            fields.push((offset, 8, Field::Bits(*word)));
            continue;
        }
        for (half_offset, half) in [(offset, *word & 0xffff_ffff), (offset + 4, *word >> 32)] {
            if !is_stored(half_offset, 4) {
                fields.push((half_offset, 4, Field::Bits(half)));
            }
        }
    }
    hold_image_slots(fields, slots)
}

/// Has the fields of a cell image, words or halves of words of plain bits,
/// say what the slots of the image `slots` hold, splitting the words that a
/// 4-byte slot is half of. Fails if a field keeps a pointer into the cell
/// the image comes from. Slots that no field covers are stored otherwise.
pub(super) fn hold_image_slots(
    fields: &mut ZoneVec<'_, ConstantField>,
    slots: &[CellSlot],
) -> Result<(), CompileFailure> {
    for slot in slots {
        let size = match slot.holds {
            CellSlotHolds::CompressedCell => 4,
            CellSlotHolds::Value | CellSlotHolds::Cell | CellSlotHolds::SelfPointer => 8,
        };
        let Some(index) = fields
            .iter()
            .position(|&(offset, field_size, _)| offset < slot.offset + size && slot.offset < offset + field_size)
        else {
            continue;
        };
        let typed = |bits: u64| match slot.holds {
            CellSlotHolds::Value => Ok(Field::Value(bits)),
            CellSlotHolds::Cell => Ok(Field::Cell(CellId::from_address(bits))),
            CellSlotHolds::CompressedCell => Ok(Field::CompressedCell(CompressedCell::from_bits(bits as u32))),
            CellSlotHolds::SelfPointer => Err(CompileFailure::CodeGeneration),
        };
        let (offset, field_size, Field::Bits(bits)) = fields[index] else {
            return Err(CompileFailure::CodeGeneration);
        };
        if offset > slot.offset || slot.offset + size > offset + field_size {
            return Err(CompileFailure::CodeGeneration);
        }
        match (field_size, size) {
            (8, 8) | (4, 4) => fields[index].2 = typed(bits)?,
            (8, 4) => {
                let (low, high) = (bits & 0xffff_ffff, bits >> 32);
                let (low, high) = if slot.offset == offset {
                    (typed(low)?, Field::Bits(high))
                } else {
                    (Field::Bits(low), typed(high)?)
                };
                fields[index] = (offset, 4, low);
                fields.push((offset + 4, 4, high));
            }
            _ => return Err(CompileFailure::CodeGeneration),
        }
    }
    Ok(())
}
