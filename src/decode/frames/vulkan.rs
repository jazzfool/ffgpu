use super::{FrameAdapter, FrameAdapterBuilder};
use crate::{
    Error, Result,
    context::{layout, pipeline_cache::PipelineCache},
    decode::frames::AdapterCallbacks,
};
use ash::vk::{self, Handle};
use ffmpeg_next::{self as ffn, sys as ff};
use std::{
    any::Any,
    pin::Pin,
    ptr::{NonNull, null_mut},
};
use wgpu::hal::vulkan as hal;

pub(crate) unsafe fn get_queue_families(
    instance: &ash::Instance,
    phydev: vk::PhysicalDevice,
) -> Vec<(
    vk::QueueFamilyProperties,
    vk::QueueFamilyVideoPropertiesKHR<'static>,
)> {
    unsafe {
        let num_qf_props = instance.get_physical_device_queue_family_properties2_len(phydev);
        let mut video_props = vec![vk::QueueFamilyVideoPropertiesKHR::default(); num_qf_props];
        let mut qf_props = vec![vk::QueueFamilyProperties2::default(); num_qf_props];
        qf_props
            .iter_mut()
            .zip(video_props.iter_mut())
            .for_each(|(qfp, vp)| {
                *qfp = qfp.push_next(vp);
            });
        instance.get_physical_device_queue_family_properties2(phydev, &mut qf_props);
        // have to collect twice because borrowck
        let qf_props: Vec<_> = qf_props
            .into_iter()
            .map(|qfp| qfp.queue_family_properties)
            .collect();
        qf_props.into_iter().zip(video_props.into_iter()).collect()
    }
}

pub(crate) unsafe fn vk_hwdevice_from_wgpu(
    adapter: &hal::Adapter,
    device: &hal::Device,
) -> Result<(*mut ff::AVBufferRef, Pin<Box<dyn Any>>)> {
    // this is mostly based on https://themaister.net/blog/2023/01/05/vulkan-video-shenanigans-ffmpeg-radv-integration-experiments/
    unsafe {
        struct Opaque {
            enabled_inst_extensions: Vec<*const i8>,
            enabled_dev_extensions: Vec<*const i8>,
        }
        let mut opaque = Box::pin(Opaque {
            enabled_inst_extensions: vec![],
            enabled_dev_extensions: vec![],
        });

        let hwctx = ff::av_hwdevice_ctx_alloc(ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VULKAN);
        let Some(hwctx) = NonNull::new(hwctx) else {
            log::error!("failed to alloc hwdevice ctx (AVVulkanDeviceContext)");
            return Err(Error::HardwareContext);
        };

        let hwdev = hwctx.as_ref().data as *mut ff::AVHWDeviceContext;
        let vk = (hwdev.as_ref().unwrap().hwctx as *mut ff::AVVulkanDeviceContext)
            .as_mut()
            .unwrap();

        let inst = adapter.shared_instance();

        vk.get_proc_addr = Some(::core::mem::transmute(
            inst.entry().static_fn().get_instance_proc_addr,
        ));
        vk.inst = ash::vk::Handle::as_raw(inst.raw_instance().handle()) as _;
        vk.phys_dev = ash::vk::Handle::as_raw(adapter.raw_physical_device()) as _;
        vk.act_dev = ash::vk::Handle::as_raw(device.raw_device().handle()) as _;
        vk.device_features = ff::VkPhysicalDeviceFeatures2 {
            sType: ash::vk::StructureType::PHYSICAL_DEVICE_FEATURES_2.as_raw(),
            pNext: null_mut(),
            features: ::core::mem::transmute(adapter.get_physical_device_features().get_core()),
        };

        opaque.enabled_inst_extensions = inst.extensions().iter().map(|s| s.as_ptr()).collect();
        opaque.enabled_dev_extensions = device
            .enabled_device_extensions()
            .iter()
            .map(|s| s.as_ptr())
            .collect();

        vk.enabled_inst_extensions = opaque.enabled_inst_extensions.as_ptr();
        vk.nb_enabled_inst_extensions = opaque.enabled_inst_extensions.len() as _;
        vk.enabled_dev_extensions = opaque.enabled_dev_extensions.as_ptr();
        vk.nb_enabled_dev_extensions = opaque.enabled_dev_extensions.len() as _;

        let qf_props = get_queue_families(inst.raw_instance(), device.raw_physical_device());

        // let's just assume the queue family that wgpu picks (always 0 btw)
        // supports gfx/compute/tx (because wgpu also assumes the same)
        vk.queue_family_index = device.queue_family_index() as _;
        vk.queue_family_comp_index = vk.queue_family_index;
        vk.queue_family_tx_index = qf_props
            .iter()
            .position(|(qfp, _)| qfp.queue_flags.contains(vk::QueueFlags::VIDEO_DECODE_KHR))
            .map(|i| i as i32)
            .unwrap_or(-1);
        vk.queue_family_decode_index = vk.queue_family_index;
        vk.queue_family_encode_index = -1;
        vk.nb_graphics_queues = 1;
        vk.nb_comp_queues = 1;
        vk.nb_tx_queues = 1;
        vk.nb_decode_queues = 1;
        vk.nb_encode_queues = 0;

        // TODO?
        vk.lock_queue = None;
        vk.unlock_queue = None;

        qf_props.iter().enumerate().for_each(|(i, (qfp, vfp))| {
            vk.qf[i] = ff::AVVulkanDeviceQueueFamily {
                idx: i as _,
                num: qfp.queue_count as _,
                flags: qfp.queue_flags.as_raw() as _,
                video_caps: vfp.video_codec_operations.as_raw() as _,
            }
        });
        vk.nb_qf = qf_props.len() as _;

        Ok((hwctx.as_ptr(), opaque))
    }
}

fn vk_count_images(vk_frame: &ff::AVVkFrame) -> usize {
    vk_frame
        .img
        .iter()
        .position(|&p| p == 0)
        .unwrap_or(vk_frame.img.len())
}

struct ImportedVulkanTexture {
    texture: wgpu::Texture,
    bg0: wgpu::BindGroup,
    identity: layout::FrameDescriptor<()>,
}

impl ImportedVulkanTexture {
    unsafe fn new(
        device: &wgpu::Device,
        pipeline_cache: &mut PipelineCache,
        frame: &ff::AVFrame,
    ) -> Self {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: frame.width as u32,
                height: frame.height as u32,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::NV12,
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });

        let views = layout::FrameDescriptor {
            planes: layout::PlaneLayout::PackedYUV420([
                texture.create_view(&wgpu::TextureViewDescriptor {
                    aspect: wgpu::TextureAspect::Plane0,
                    ..Default::default()
                }),
                texture.create_view(&wgpu::TextureViewDescriptor {
                    aspect: wgpu::TextureAspect::Plane1,
                    ..Default::default()
                }),
            ]),
            depth: layout::Depth::D8,
        };

        let bg0 = pipeline_cache.bind_frame_textures(&views, frame.colorspace.into());

        ImportedVulkanTexture {
            texture,
            bg0,
            identity: views.as_identity(),
        }
    }

    unsafe fn import_vk_frame(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        callbacks: &AdapterCallbacks,
        hw_frames_ctx: &mut ff::AVHWFramesContext,
        vk_frames_ctx: &ff::AVVulkanFramesContext,
        vk_frame: &mut ff::AVVkFrame,
    ) -> Result<()> {
        unsafe {
            if vk_count_images(vk_frame) != 1 {
                return Err(Error::InvalidFrame);
            }

            if let Some(lock) = vk_frames_ctx.lock_frame
                && let Some(unlock) = vk_frames_ctx.unlock_frame
            {
                let hw_frames_ctx = hw_frames_ctx as *mut _;
                let vk_frame = vk_frame as *mut _;
                lock(hw_frames_ctx, vk_frame);
                callbacks.on_post_submit(move || {
                    unlock(hw_frames_ctx, vk_frame);
                });
            }

            let src_texture = device
                .as_hal::<wgpu::hal::vulkan::Api>()
                .unwrap()
                .texture_from_raw(
                    vk::Image::from_raw(vk_frame.img[0]),
                    &wgpu::hal::TextureDescriptor {
                        label: None,
                        size: self.texture.size(),
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: wgpu::TextureFormat::NV12,
                        usage: wgpu::TextureUses::COPY_SRC,
                        memory_flags: wgpu::hal::MemoryFlags::empty(),
                        view_formats: vec![],
                    },
                    Some(Box::new(|| {})),
                    wgpu::hal::vulkan::TextureMemory::External,
                );

            let src_texture = device.create_texture_from_hal::<wgpu::hal::vulkan::Api>(
                src_texture,
                &wgpu::TextureDescriptor {
                    label: None,
                    size: self.texture.size(),
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::NV12,
                    usage: wgpu::TextureUsages::COPY_SRC,
                    view_formats: &[],
                },
            );

            // if let Some(unlock) = vk_frames_ctx.unlock_frame {
            // unlock(hw_frames_ctx as *mut _, vk_frame as *mut _);
            // }

            encoder.copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &src_texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyTextureInfo {
                    texture: &self.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                self.texture.size(),
            );

            Ok(())
        }
    }
}

pub struct VulkanFrameAdapter {
    texture: Option<ImportedVulkanTexture>,
}

impl FrameAdapterBuilder for VulkanFrameAdapter {
    unsafe fn new(decoder: NonNull<ff::AVCodecContext>) -> Result<Self> {
        Ok(VulkanFrameAdapter { texture: None })
    }

    fn supports_format(format: ff::AVPixelFormat) -> bool {
        format == ff::AVPixelFormat::AV_PIX_FMT_VULKAN
    }
}

impl FrameAdapter for VulkanFrameAdapter {
    unsafe fn import_frame(
        &mut self,
        frame: NonNull<ff::AVFrame>,
        instance: &wgpu::Instance,
        adapter: &wgpu::Adapter,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        pipeline_cache: &mut PipelineCache,
        callbacks: &AdapterCallbacks,
    ) -> Result<()> {
        unsafe {
            let frame = frame.as_ref();

            if frame.format != ff::AVPixelFormat::AV_PIX_FMT_VULKAN as i32 {
                return Err(Error::UnsupportedPixelFormat);
            }

            if frame.hw_frames_ctx.is_null() {
                // ???
                return Err(Error::InvalidFrame);
            }

            let hw_frames_ctx = &mut *((*frame.hw_frames_ctx).data as *mut ff::AVHWFramesContext);
            let vk_frames_ctx = &*(hw_frames_ctx.hwctx as *const ff::AVVulkanFramesContext);

            if frame.hw_frames_ctx.is_null()
                || hw_frames_ctx.sw_format != ff::AVPixelFormat::AV_PIX_FMT_NV12
            {
                return Err(Error::UnsupportedBackend);
            }

            let vk_frame = (frame.data[0] as *mut ff::AVVkFrame)
                .as_mut()
                .ok_or(Error::InvalidFrame)?;

            if device.adapter_info().backend != wgpu::Backend::Vulkan {
                // TODO(jazzfool): it's entirely possible (and within our interests) to support importing vulkan frames
                // to non-vulkan wgpu backends (e.g., vp9 decode can only be accelerated with vulkan)
                return Err(Error::UnsupportedBackend);
            }

            let texture = self
                .texture
                .get_or_insert_with(|| ImportedVulkanTexture::new(device, pipeline_cache, frame));
            texture.import_vk_frame(
                device,
                encoder,
                callbacks,
                hw_frames_ctx,
                vk_frames_ctx,
                vk_frame,
            )?;
        }

        Ok(())
    }

    fn layout_identity(&self) -> Option<layout::FrameDescriptor<()>> {
        self.texture.as_ref().map(|texture| texture.identity)
    }

    fn bind_group(&self) -> Option<&wgpu::BindGroup> {
        self.texture.as_ref().map(|texture| &texture.bg0)
    }

    fn name(&self) -> &'static str {
        "Vulkan"
    }
}
