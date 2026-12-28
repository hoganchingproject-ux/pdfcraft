// Copyright 2025 the Vello Authors
// SPDX-License-Identifier: Apache-2.0 OR MIT

use crate::Level;
use crate::dispatch::multi_threaded::{
    CoarseTask, CoarseTaskType, RenderTask, RenderTaskType, SceneState,
};
use alloc::sync::Arc;
use std::vec::Vec;
use vello_common::clip::PathDataRef;
use vello_common::strip_generator::{GenerationMode, StripGenerator, StripStorage};

/// PdfCraft patch (2): coverage values a worker takes from the scene's budget at a time.
const COVERAGE_BLOCK: usize = 1 << 20;

#[derive(Debug)]
pub(crate) struct Worker {
    strip_generator: StripGenerator,
    strip_storage: StripStorage,
    thread_id: u8,
    /// PdfCraft patch (2): the scene's coverage budget, shared by its workers.
    scene: Arc<SceneState>,
    /// PdfCraft patch (2): the coverage values this worker has taken from that budget.
    granted: usize,
}

impl Worker {
    pub(crate) fn new(
        width: u16,
        height: u16,
        thread_id: u8,
        level: Level,
        scene: Arc<SceneState>,
    ) -> Self {
        let strip_generator = StripGenerator::new(width, height, level);
        let strip_storage = StripStorage::default();

        Self {
            strip_generator,
            strip_storage,
            thread_id,
            scene,
            granted: 0,
        }
    }

    /// PdfCraft patch (2): whether the scene has room for the coverage of one more path (at most
    /// the whole surface, twice to be safe, as in the single-threaded dispatcher). The room is
    /// taken from the budget before the path is drawn, so the workers together never store more
    /// than the limit. Once there is none, the path and every later one are left out.
    fn room_for_path(&mut self) -> bool {
        if self.scene.coverage_full() {
            return false;
        }
        let surface =
            usize::from(self.strip_generator.width()) * usize::from(self.strip_generator.height());
        let needed = surface.saturating_mul(2);
        if self.strip_storage.alphas.len().saturating_add(needed) <= self.granted {
            return true;
        }
        // Taken in blocks, so that small paths rarely touch the shared counter.
        for amount in [needed.max(COVERAGE_BLOCK), needed] {
            if self.scene.reserve_coverage(amount) {
                self.granted = self.granted.saturating_add(amount);
                return true;
            }
        }
        self.scene.set_coverage_full();
        false
    }

    pub(crate) fn init(&mut self, alphas: Vec<u8>) {
        self.strip_storage.alphas = alphas;
    }

    pub(crate) fn thread_id(&self) -> u8 {
        self.thread_id
    }

    pub(crate) fn reset(&mut self) {
        self.strip_generator.reset();
        self.granted = 0;
    }

    pub(crate) fn run_render_task(&mut self, mut render_task: RenderTask) -> CoarseTask {
        let num_tasks = render_task.allocation_group.render_tasks.len();
        self.strip_storage.strips.clear();
        self.strip_storage
            .set_generation_mode(GenerationMode::Append);
        let path_clip = render_task.clip_path.as_ref().map(|c| PathDataRef {
            strips: c.strips.as_ref(),
            alphas: c.alphas.as_ref(),
            bbox: c.bbox,
        });

        for task in render_task
            .allocation_group
            .render_tasks
            .drain(0..num_tasks)
        {
            match task {
                RenderTaskType::FillPath {
                    path_range,
                    transform,
                    paint,
                    fill_rule,
                    blend_mode,
                    aliasing_threshold,
                    mask,
                } => {
                    if !self.room_for_path() {
                        continue;
                    }
                    let start = self.strip_storage.strips.len() as u32;
                    let path = &render_task.allocation_group.path
                        [path_range.start as usize..path_range.end as usize];

                    self.strip_generator.generate_filled_path(
                        path.iter().copied(),
                        fill_rule,
                        transform,
                        aliasing_threshold,
                        &mut self.strip_storage,
                        path_clip,
                    );
                    let end = self.strip_storage.strips.len() as u32;

                    let coarse_command = CoarseTaskType::RenderPath {
                        thread_id: self.thread_id,
                        strips: start..end,
                        blend_mode,
                        paint,
                        mask,
                    };

                    render_task
                        .allocation_group
                        .coarse_tasks
                        .push(coarse_command);
                }
                RenderTaskType::StrokePath {
                    path_range,
                    transform,
                    paint,
                    blend_mode,
                    stroke,
                    aliasing_threshold,
                    mask,
                } => {
                    if !self.room_for_path() {
                        continue;
                    }
                    let start = self.strip_storage.strips.len() as u32;
                    let path = &render_task.allocation_group.path
                        [path_range.start as usize..path_range.end as usize];

                    self.strip_generator.generate_stroked_path(
                        path.iter().copied(),
                        &stroke,
                        transform,
                        aliasing_threshold,
                        &mut self.strip_storage,
                        path_clip,
                    );
                    let end = self.strip_storage.strips.len() as u32;

                    let coarse_command = CoarseTaskType::RenderPath {
                        thread_id: self.thread_id,
                        strips: start..end,
                        blend_mode,
                        paint,
                        mask,
                    };

                    render_task
                        .allocation_group
                        .coarse_tasks
                        .push(coarse_command);
                }
                RenderTaskType::PushLayer {
                    clip_path,
                    blend_mode,
                    opacity,
                    mask,
                    fill_rule,
                    aliasing_threshold,
                } => {
                    // PdfCraft patch (2): without room for its clip the layer goes unclipped, as
                    // nothing can be drawn into it any more either.
                    let clip = if let Some((path_range, transform)) =
                        clip_path.filter(|_| self.room_for_path())
                    {
                        let start = self.strip_storage.strips.len() as u32;
                        let path = &render_task.allocation_group.path
                            [path_range.start as usize..path_range.end as usize];

                        self.strip_generator.generate_filled_path(
                            path.iter().copied(),
                            fill_rule,
                            transform,
                            aliasing_threshold,
                            &mut self.strip_storage,
                            path_clip,
                        );

                        let end = self.strip_storage.strips.len() as u32;

                        Some(start..end)
                    } else {
                        None
                    };

                    let coarse_command = CoarseTaskType::PushLayer {
                        thread_id: self.thread_id,
                        clip_path: clip,
                        blend_mode,
                        mask,
                        opacity,
                    };

                    render_task
                        .allocation_group
                        .coarse_tasks
                        .push(coarse_command);
                }
                #[cfg(test)]
                RenderTaskType::Panic => panic!("asked to by a test"),
                RenderTaskType::PopLayer => {
                    render_task
                        .allocation_group
                        .coarse_tasks
                        .push(CoarseTaskType::PopLayer);
                }
            }
        }

        let taken_strips = std::mem::replace(
            &mut self.strip_storage.strips,
            render_task.allocation_group.strips,
        );
        render_task.allocation_group.strips = taken_strips;

        CoarseTask {
            allocation_group: render_task.allocation_group,
        }
    }

    pub(crate) fn finalize(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.strip_storage.alphas)
    }
}
