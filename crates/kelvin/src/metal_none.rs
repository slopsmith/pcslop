//! Stands in for metal.rs where there is no Metal.

use std::sync::Arc;

use crate::context::Context;
use crate::target::{Clear, Surface};
use crate::{Chip, Copy2d, Fill2d, Memory, Stats, WrittenPages};

pub(crate) enum Metal {}

#[derive(Clone, Default)]
pub(crate) struct Counted;

impl Counted {
    pub fn value(&self) -> u32 {
        0
    }
}

impl Metal {
    pub fn new(_: &mut [u8], _: Chip) -> Option<Metal> {
        None
    }

    pub fn finished(&self) -> u64 {
        match *self {}
    }

    pub fn busy(&self) -> bool {
        match *self {}
    }

    pub fn flush(&mut self) -> u64 {
        match *self {}
    }

    pub fn wait_all(&mut self) {
        match *self {}
    }

    pub fn doorbell(&mut self) {
        match *self {}
    }

    pub fn note_written(&mut self, _: Arc<WrittenPages>) {
        match *self {}
    }

    pub fn vram_written(&mut self, _: usize, _: usize) {
        match *self {}
    }

    pub fn writes_pending(&mut self, _: usize, _: usize) -> bool {
        match *self {}
    }

    pub fn settle(&mut self, _: &[(usize, usize)], _: &[(usize, usize)]) {
        match *self {}
    }

    pub fn fold_counts(&mut self) -> u32 {
        match *self {}
    }

    pub fn open_counts(&mut self) -> Counted {
        match *self {}
    }

    pub fn clear_counts(&mut self) {
        match *self {}
    }

    pub fn stats(&self, _: &mut Stats) {
        match *self {}
    }

    pub fn draw(&mut self, _: &mut Context, _: &mut dyn Memory, _: &mut Stats) -> bool {
        match *self {}
    }

    pub fn clear(&mut self, _: &Surface, _: &Clear) -> bool {
        match *self {}
    }

    pub fn copy(&mut self, _: &Copy2d) -> bool {
        match *self {}
    }

    pub fn fill(&mut self, _: &Fill2d) -> bool {
        match *self {}
    }
}
