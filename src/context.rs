pub(crate) mod layout;
pub(crate) mod pipeline_cache;

use crate::{
    decode::{audio::AudioSink, frames::AdapterCallbacks},
    error::Result,
    video::Video,
};
use crossbeam_channel::{Receiver, unbounded};
use pipeline_cache::PipelineCache;
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

pub struct Context {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline_cache: Arc<Mutex<PipelineCache>>,
    callbacks: AdapterCallbacks,
    pre_submit: Receiver<Box<dyn FnOnce()>>,
    post_submit: Receiver<Box<dyn FnOnce()>>,
}

impl Context {
    pub fn new(
        instance: &wgpu::Instance,
        adapter: &wgpu::Adapter,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
    ) -> Result<Self> {
        ffmpeg_next::init()?;

        let instance = instance.clone();
        let adapter = adapter.clone();
        let device = device.clone();
        let queue = queue.clone();

        let pipeline_cache = Arc::new(Mutex::new(PipelineCache::new(device.clone())));

        let (pre_submit_tx, pre_submit) = unbounded();
        let (post_submit_tx, post_submit) = unbounded();
        let callbacks = AdapterCallbacks {
            pre_submit: pre_submit_tx,
            post_submit: post_submit_tx,
        };

        Ok(Context {
            instance,
            adapter,
            device,
            queue,
            pipeline_cache,
            callbacks,
            pre_submit,
            post_submit,
        })
    }

    pub fn create_video<P>(&mut self, path: &P) -> Result<(Video, AudioSink)>
    where
        P: AsRef<Path> + ?Sized,
    {
        Video::new(
            self.instance.clone(),
            self.adapter.clone(),
            self.device.clone(),
            self.queue.clone(),
            self.pipeline_cache.clone(),
            self.callbacks.clone(),
            path,
        )
    }

    pub fn with_submit(&mut self, f: impl FnOnce()) {
        while let Ok(pre) = self.pre_submit.try_recv() {
            pre();
        }
        f();
        while let Ok(post) = self.post_submit.try_recv() {
            post();
        }
    }
}
