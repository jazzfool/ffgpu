pub(crate) mod context;
pub(crate) mod decode;
pub(crate) mod error;
pub(crate) mod video;

pub use context::Context;
pub use decode::{
    audio::{AudioMetadata, AudioParameters, AudioSink, DeviceAudioSink},
    video::VideoMetadata,
};
pub use error::{Error, Result};
pub use video::{SeekMode, Video};

pub async fn request_wgpu_device(
    adapter: &wgpu::Adapter,
    desc: &wgpu::DeviceDescriptor<'_>,
) -> std::result::Result<(wgpu::Device, wgpu::Queue), wgpu::RequestDeviceError> {
    let desc = wgpu::DeviceDescriptor {
        required_features: desc
            .required_features
            .union(required_wgpu_device_features(adapter)),
        ..desc.clone()
    };
    match adapter.get_info().backend {
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        wgpu::Backend::Vulkan => unsafe {
            let hal_adapter = adapter.as_hal::<wgpu::hal::api::Vulkan>().unwrap();

            let mut sync2 =
                ash::vk::PhysicalDeviceSynchronization2Features::default().synchronization2(true);
            let decode_idx = decode::frames::vulkan::get_queue_families(
                hal_adapter.shared_instance().raw_instance(),
                hal_adapter.raw_physical_device(),
            )
            .iter()
            .position(|(qfp, _)| {
                qfp.queue_flags
                    .contains(ash::vk::QueueFlags::VIDEO_DECODE_KHR)
            });

            hal_adapter
                .open_with_callback(
                    desc.required_features,
                    &desc.required_limits,
                    &desc.memory_hints,
                    Some(Box::new(|args| {
                        args.queue_create_infos.iter_mut().for_each(|qci| {
                            *qci = qci.queue_priorities(&[1f32; 8]);
                        });
                        if let Some(decode_idx) = decode_idx {
                            args.queue_create_infos.push(
                                ash::vk::DeviceQueueCreateInfo::default()
                                    .queue_family_index(decode_idx as _)
                                    .queue_priorities(&[1f32; 1]),
                            );
                        }
                        args.extensions.push(c"VK_KHR_video_queue");
                        args.extensions.push(c"VK_KHR_video_decode_queue");
                        args.extensions.push(c"VK_KHR_video_decode_h264");
                        *args.create_info = args.create_info.push_next(&mut sync2);
                    })),
                )
                .map(|open| adapter.create_device_from_hal(open, &desc))
                .unwrap()
        },
        _ => adapter.request_device(&desc).await,
    }
}

#[cfg(target_os = "windows")]
pub fn required_wgpu_device_features(adapter: &wgpu::Adapter) -> wgpu::Features {
    match adapter.get_info().backend {
        wgpu::Backend::Vulkan => {
            wgpu::Features::TEXTURE_FORMAT_NV12
                | wgpu::Features::TEXTURE_FORMAT_P010
                | wgpu::Features::TEXTURE_FORMAT_16BIT_NORM
                | wgpu::Features::VULKAN_EXTERNAL_MEMORY_WIN32
        }
        wgpu::Backend::Dx12 => {
            wgpu::Features::TEXTURE_FORMAT_NV12
                | wgpu::Features::TEXTURE_FORMAT_P010
                | wgpu::Features::TEXTURE_FORMAT_16BIT_NORM
        }
        _ => wgpu::Features::empty(),
    }
}

#[cfg(target_os = "macos")]
pub fn required_wgpu_device_features(_adapter: &wgpu::Adapter) -> wgpu::Features {
    wgpu::Features::empty()
}

#[cfg(target_os = "linux")]
pub fn required_wgpu_device_features(_adapter: &wgpu::Adapter) -> wgpu::Features {
    wgpu::Features::empty()
}
