//! Vulkan side of batch 1: instance, device, optional swapchain, the 1280x720 front image.

use crate::Config;
use ash::{ext, khr, vk, Device, Entry, Instance};
use raw_window_handle::{RawDisplayHandle, RawWindowHandle};
use std::ffi::{c_char, CStr};
use std::time::{Duration, Instant};

pub const WIDTH: u32 = 1280;
pub const HEIGHT: u32 = 720;
const FRONT_FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;

/// Raw handles of the launcher's window (created on its main thread, which keeps it alive).
#[derive(Debug, Clone, Copy)]
pub struct WindowHandles {
    pub display: RawDisplayHandle,
    pub window: RawWindowHandle,
}
// SAFETY: the handles are plain identifiers; the window outlives the process' use of them.
unsafe impl Send for WindowHandles {}
// SAFETY: as above, the handles are only read.
unsafe impl Sync for WindowHandles {}

struct Surf {
    surface_fn: khr::surface::Instance,
    swapchain_fn: khr::swapchain::Device,
    surface: vk::SurfaceKHR,
    swapchain: vk::SwapchainKHR,
    images: Vec<vk::Image>,
    done: Vec<vk::Semaphore>,
    acquire: vk::Semaphore,
    extent: vk::Extent2D,
    format: vk::SurfaceFormatKHR,
}

pub struct Gpu {
    _entry: Entry,
    pub(crate) instance: Instance,
    _debug: Option<(ext::debug_utils::Instance, vk::DebugUtilsMessengerEXT)>,
    pub(crate) phys: vk::PhysicalDevice,
    pub(crate) device: Device,
    pub(crate) shaders: crate::geom::FxMap<u32, crate::shaders::Shader>,
    /// Shaders translated at run time: content hash of the container -> the address it is registered under.
    pub(crate) rt_shaders: std::collections::HashMap<u64, u32>,
    /// What each run-time shader object held when it was last read.
    pub(crate) rt_seen: std::collections::HashMap<u32, crate::shaders::Seen>,
    /// Disk cache of the run-time translations.
    pub(crate) rt_dir: Option<std::path::PathBuf>,
    pub(crate) images: crate::geom::FxMap<u32, crate::res::GpuImage>,
    pub(crate) queue: vk::Queue,
    pub(crate) cmd: vk::CommandBuffer,
    pub(crate) fence: vk::Fence,
    front: vk::Image,
    pub(crate) garbage: Vec<crate::res::GpuImage>,
    /// Replaced images kept for reuse (same size, format and kind).
    pub(crate) tick: u64,
    /// `tick` at the ends of the last two frames.
    pub(crate) frame_ticks: [u64; 2],
    pub(crate) pool: Vec<crate::res::GpuImage>,
    pub(crate) r: crate::draw::Renderer,
    last_front: u32,
    pub(crate) readback: Option<(vk::Buffer, *mut u8)>,
    surf: Option<Surf>,
    deadline: Instant,
    pub(crate) dump_dir: Option<std::path::PathBuf>,
    dump_at: Vec<u64>,
}

// SAFETY: every use goes through one mutex; the raw mapping is only touched under it.
unsafe impl Send for Gpu {}

unsafe extern "system" fn debug_cb(
    sev: vk::DebugUtilsMessageSeverityFlagsEXT,
    _ty: vk::DebugUtilsMessageTypeFlagsEXT,
    data: *const vk::DebugUtilsMessengerCallbackDataEXT<'_>,
    _user: *mut std::ffi::c_void,
) -> vk::Bool32 {
    // SAFETY: the loader passes a valid callback structure.
    let msg = unsafe { CStr::from_ptr((*data).p_message) };
    eprintln!("[vk {sev:?}] {}", msg.to_string_lossy());
    vk::FALSE
}

fn vkerr(e: vk::Result) -> String {
    format!("{e:?}")
}

pub(crate) fn find_memory(inst: &Instance, phys: vk::PhysicalDevice, bits: u32, want: vk::MemoryPropertyFlags) -> Option<u32> {
    // SAFETY: valid physical device.
    let p = unsafe { inst.get_physical_device_memory_properties(phys) };
    (0..p.memory_type_count).find(|&i| bits & (1 << i) != 0 && p.memory_types[i as usize].property_flags.contains(want))
}

impl Gpu {
    pub fn new(cfg: &Config) -> Result<Gpu, String> {
        // SAFETY: loads the system Vulkan loader.
        let entry = unsafe { Entry::load() }.map_err(|e| format!("Vulkan loader: {e}"))?;
        let windowed = !cfg.headless && cfg.window.is_some();
        let mut exts: Vec<*const c_char> = Vec::new();
        if windowed {
            exts.push(khr::surface::NAME.as_ptr());
            match cfg.window.unwrap().display {
                RawDisplayHandle::Wayland(_) => exts.push(khr::wayland_surface::NAME.as_ptr()),
                RawDisplayHandle::Xlib(_) => exts.push(khr::xlib_surface::NAME.as_ptr()),
                RawDisplayHandle::Xcb(_) => exts.push(khr::xcb_surface::NAME.as_ptr()),
                d => return Err(format!("unsupported display handle {d:?}")),
            }
        }
        let validation_wanted = cfg!(debug_assertions) || std::env::var_os("WN_VK_VALIDATION").is_some_and(|v| v == "1");
        const LAYER: &CStr = c"VK_LAYER_KHRONOS_validation";
        // SAFETY: plain enumeration.
        let have_layer = validation_wanted
            && unsafe { entry.enumerate_instance_layer_properties() }
                .unwrap_or_default()
                .iter()
                .any(|l| l.layer_name_as_c_str().is_ok_and(|n| n == LAYER));
        let layers = [LAYER.as_ptr()];
        if have_layer {
            exts.push(ext::debug_utils::NAME.as_ptr());
        }
        let app = vk::ApplicationInfo::default().application_name(c"waternoose").api_version(vk::API_VERSION_1_3);
        let mut ci = vk::InstanceCreateInfo::default().application_info(&app).enabled_extension_names(&exts);
        if have_layer {
            ci = ci.enabled_layer_names(&layers);
        }
        // SAFETY: structures live through the call.
        let instance = unsafe { entry.create_instance(&ci, None) }.map_err(vkerr)?;
        let debug = if have_layer {
            let du = ext::debug_utils::Instance::new(&entry, &instance);
            let info = vk::DebugUtilsMessengerCreateInfoEXT::default()
                .message_severity(vk::DebugUtilsMessageSeverityFlagsEXT::WARNING | vk::DebugUtilsMessageSeverityFlagsEXT::ERROR)
                .message_type(vk::DebugUtilsMessageTypeFlagsEXT::GENERAL | vk::DebugUtilsMessageTypeFlagsEXT::VALIDATION)
                .pfn_user_callback(Some(debug_cb));
            // SAFETY: valid instance with the extension enabled.
            let m = unsafe { du.create_debug_utils_messenger(&info, None) }.map_err(vkerr)?;
            Some((du, m))
        } else {
            None
        };

        let surf = if windowed { Some(create_surface(&entry, &instance, cfg.window.unwrap())?) } else { None };

        // Physical device: discrete first, with a graphics queue (that can present, when windowed).
        // SAFETY: valid instance.
        let phys_list = unsafe { instance.enumerate_physical_devices() }.map_err(vkerr)?;
        let mut best: Option<(u32, vk::PhysicalDevice, u32)> = None;
        for &p in &phys_list {
            // SAFETY: valid handles throughout.
            let (props, fams) = unsafe { (instance.get_physical_device_properties(p), instance.get_physical_device_queue_family_properties(p)) };
            let family = fams.iter().enumerate().position(|(i, f)| {
                f.queue_flags.contains(vk::QueueFlags::GRAPHICS)
                    && surf.as_ref().is_none_or(|s| unsafe { s.0.get_physical_device_surface_support(p, i as u32, s.1) }.unwrap_or(false))
            });
            let Some(family) = family else { continue };
            let rank = match props.device_type {
                vk::PhysicalDeviceType::DISCRETE_GPU => 3,
                vk::PhysicalDeviceType::INTEGRATED_GPU => 2,
                _ => 1,
            };
            if best.is_none_or(|b| rank > b.0) {
                best = Some((rank, p, family as u32));
            }
        }
        let (_, phys, family) = best.ok_or("no suitable Vulkan device")?;
        // SAFETY: valid physical device.
        let props = unsafe { instance.get_physical_device_properties(phys) };
        eprintln!(
            "[gpu] Vulkan device: {} ({:?}){}",
            props.device_name_as_c_str().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
            props.device_type,
            if have_layer { ", validation on" } else { "" }
        );

        let prio = [1.0f32];
        let qci = [vk::DeviceQueueCreateInfo::default().queue_family_index(family).queue_priorities(&prio)];
        let mut dev_exts = if windowed { vec![khr::swapchain::NAME.as_ptr()] } else { vec![] };
        // Vertex layouts then are not part of the pipeline: Far Cry 3 draws with thousands of layout/shader pairs
        // and compiling a pipeline for each cost milliseconds of CPU.
        // SAFETY: valid physical device.
        let dyn_vi = unsafe { instance.enumerate_device_extension_properties(phys) }
            .is_ok_and(|v| v.iter().any(|e| e.extension_name_as_c_str().is_ok_and(|n| n == ash::ext::vertex_input_dynamic_state::NAME)))
            && std::env::var_os("WN_NO_DYN_VI").is_none();
        if dyn_vi {
            dev_exts.push(ash::ext::vertex_input_dynamic_state::NAME.as_ptr());
        }
        // The guest's constant depth offset is absolute, the depth buffer here is a float one whose core bias unit
        // shrinks with the depth: the float representation takes the guest value as it is.
        let mut fdb = vk::PhysicalDeviceDepthBiasControlFeaturesEXT::default();
        // SAFETY: valid physical device and structures.
        unsafe { instance.get_physical_device_features2(phys, &mut vk::PhysicalDeviceFeatures2::default().push_next(&mut fdb)) };
        // SAFETY: valid physical device.
        let float_bias = unsafe { instance.enumerate_device_extension_properties(phys) }
            .is_ok_and(|v| v.iter().any(|e| e.extension_name_as_c_str().is_ok_and(|n| n == ash::ext::depth_bias_control::NAME)))
            && fdb.depth_bias_control == vk::TRUE
            && fdb.float_representation == vk::TRUE;
        if float_bias {
            dev_exts.push(ash::ext::depth_bias_control::NAME.as_ptr());
        }
        let mut fdb = vk::PhysicalDeviceDepthBiasControlFeaturesEXT::default().depth_bias_control(true).float_representation(true);
        let mut f13 = vk::PhysicalDeviceVulkan13Features::default().dynamic_rendering(true);
        let mut fvi = vk::PhysicalDeviceVertexInputDynamicStateFeaturesEXT::default().vertex_input_dynamic_state(true);
        let mut dci = vk::DeviceCreateInfo::default().queue_create_infos(&qci).enabled_extension_names(&dev_exts).push_next(&mut f13);
        if dyn_vi {
            dci = dci.push_next(&mut fvi);
        }
        if float_bias {
            dci = dci.push_next(&mut fdb);
        }
        // SAFETY: valid physical device and structures.
        let device = unsafe { instance.create_device(phys, &dci, None) }.map_err(vkerr)?;
        // SAFETY: queue 0 of the family was requested.
        let queue = unsafe { device.get_device_queue(family, 0) };
        let mut slot_cmds = Vec::new();
        // SAFETY: valid device throughout the block.
        let (cmd, fence, front) = unsafe {
            let pool = device
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default().queue_family_index(family).flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                    None,
                )
                .map_err(vkerr)?;
            let bufs = device
                .allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(crate::draw::slot_count()))
                .map_err(vkerr)?;
            for &c in &bufs {
                slot_cmds.push((c, device.create_fence(&vk::FenceCreateInfo::default(), None).map_err(vkerr)?));
            }
            let (cmd, fence) = slot_cmds[0];
            let img = device
                .create_image(
                    &vk::ImageCreateInfo::default()
                        .image_type(vk::ImageType::TYPE_2D)
                        .format(FRONT_FORMAT)
                        .extent(vk::Extent3D { width: WIDTH, height: HEIGHT, depth: 1 })
                        .mip_levels(1)
                        .array_layers(1)
                        .samples(vk::SampleCountFlags::TYPE_1)
                        .tiling(vk::ImageTiling::OPTIMAL)
                        .usage(vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED)
                        .initial_layout(vk::ImageLayout::UNDEFINED),
                    None,
                )
                .map_err(vkerr)?;
            let req = device.get_image_memory_requirements(img);
            let mt = find_memory(&instance, phys, req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL).ok_or("no device-local memory")?;
            let mem = device.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(mt), None).map_err(vkerr)?;
            device.bind_image_memory(img, mem, 0).map_err(vkerr)?;
            (cmd, fence, img)
        };
        let (instance2, device2) = (instance.clone(), device.clone());
        let mut shaders = match &cfg.shader_dir {
            Some(d) => crate::shaders::load(&device, d)?,
            None => Default::default(),
        };
        for d in &cfg.more_shader_dirs {
            shaders.extend(crate::shaders::load(&device, d)?);
        }
        let mut r = crate::draw::Renderer::new(&instance, phys, &device, &slot_cmds, dyn_vi, float_bias)?;
        let rt_dir = cfg.shader_dir.as_ref().map(|d| d.join(format!("rt-v{}", crate::shaders::RT_CACHE_VERSION)));
        if let (Some(dir), Some(rt)) = (&cfg.shader_dir, &rt_dir) {
            let id = crate::pipes::DeviceIdentity { vendor: props.vendor_id, device: props.device_id, uuid: props.pipeline_cache_uuid };
            r.pipes.open(dir, rt, id, shaders.values().map(|s| (s.id, s.module)).collect());
        }
        let mut g = Gpu {
            r,
            garbage: Vec::new(),
            pool: Vec::new(),
            tick: 0,
            frame_ticks: [0; 2],
            last_front: 0,
            shaders,
            rt_shaders: std::collections::HashMap::new(),
            rt_seen: std::collections::HashMap::new(),
            rt_dir,
            images: Default::default(),
            _entry: entry,
            instance,
            _debug: debug,
            phys,
            device,
            queue,
            cmd,
            fence,
            front,
            readback: None,
            surf: surf.map(|(surface_fn, surface)| Surf {
                surface_fn,
                swapchain_fn: khr::swapchain::Device::new(&instance2, &device2),
                surface,
                swapchain: vk::SwapchainKHR::null(),
                images: Vec::new(),
                done: Vec::new(),
                acquire: vk::Semaphore::null(),
                extent: vk::Extent2D::default(),
                format: vk::SurfaceFormatKHR::default(),
            }),
            deadline: Instant::now(),
            dump_dir: cfg.dump_dir.clone(),
            dump_at: cfg.dump_at.clone(),
        };
        if let Some(dir) = &cfg.dump_dir {
            g.readback = Some(g.create_readback()?);
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        if g.surf.is_some() {
            g.create_swapchain()?;
        }
        Ok(g)
    }

    fn create_readback(&self) -> Result<(vk::Buffer, *mut u8), String> {
        let size = (WIDTH * HEIGHT * 8) as u64;
        // SAFETY: valid device; the memory stays mapped for the life of the process.
        unsafe {
            let buf = self
                .device
                .create_buffer(&vk::BufferCreateInfo::default().size(size).usage(vk::BufferUsageFlags::TRANSFER_DST), None)
                .map_err(vkerr)?;
            let req = self.device.get_buffer_memory_requirements(buf);
            let mt = find_memory(
                &self.instance,
                self.phys,
                req.memory_type_bits,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            )
            .ok_or("no host-visible memory")?;
            let mem = self.device.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(mt), None).map_err(vkerr)?;
            self.device.bind_buffer_memory(buf, mem, 0).map_err(vkerr)?;
            let p = self.device.map_memory(mem, 0, size, vk::MemoryMapFlags::empty()).map_err(vkerr)?;
            Ok((buf, p.cast()))
        }
    }

    fn create_swapchain(&mut self) -> Result<(), String> {
        let s = self.surf.as_mut().unwrap();
        // SAFETY: valid handles throughout.
        unsafe {
            let caps = s.surface_fn.get_physical_device_surface_capabilities(self.phys, s.surface).map_err(vkerr)?;
            let formats = s.surface_fn.get_physical_device_surface_formats(self.phys, s.surface).map_err(vkerr)?;
            let format = formats
                .iter()
                .copied()
                .find(|f| f.format == vk::Format::B8G8R8A8_UNORM || f.format == vk::Format::R8G8B8A8_UNORM)
                .unwrap_or(formats[0]);
            let extent = if caps.current_extent.width != u32::MAX {
                caps.current_extent
            } else {
                vk::Extent2D {
                    width: WIDTH.clamp(caps.min_image_extent.width, caps.max_image_extent.width),
                    height: HEIGHT.clamp(caps.min_image_extent.height, caps.max_image_extent.height),
                }
            };
            s.extent = extent;
            if extent.width == 0 || extent.height == 0 {
                return Ok(()); // minimised: nothing to present until it comes back
            }
            let mut count = caps.min_image_count + 1;
            if caps.max_image_count != 0 {
                count = count.min(caps.max_image_count);
            }
            let alpha = [vk::CompositeAlphaFlagsKHR::OPAQUE, vk::CompositeAlphaFlagsKHR::INHERIT, vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED, vk::CompositeAlphaFlagsKHR::POST_MULTIPLIED]
                .into_iter()
                .find(|a| caps.supported_composite_alpha.contains(*a))
                .unwrap_or(vk::CompositeAlphaFlagsKHR::OPAQUE);
            let old = s.swapchain;
            let info = vk::SwapchainCreateInfoKHR::default()
                .surface(s.surface)
                .min_image_count(count)
                .image_format(format.format)
                .image_color_space(format.color_space)
                .image_extent(extent)
                .image_array_layers(1)
                .image_usage(vk::ImageUsageFlags::TRANSFER_DST)
                .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
                .pre_transform(caps.current_transform)
                .composite_alpha(alpha)
                .present_mode(vk::PresentModeKHR::FIFO)
                .clipped(true)
                .old_swapchain(old);
            self.device.device_wait_idle().map_err(vkerr)?;
            s.swapchain = s.swapchain_fn.create_swapchain(&info, None).map_err(vkerr)?;
            if old != vk::SwapchainKHR::null() {
                s.swapchain_fn.destroy_swapchain(old, None);
            }
            s.format = format;
            s.images = s.swapchain_fn.get_swapchain_images(s.swapchain).map_err(vkerr)?;
            for d in s.done.drain(..) {
                self.device.destroy_semaphore(d, None);
            }
            for _ in 0..s.images.len() {
                s.done.push(self.device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None).map_err(vkerr)?);
            }
        }
        Ok(())
    }

    pub(crate) fn barrier(&self, image: vk::Image, from: vk::ImageLayout, to: vk::ImageLayout, src: vk::AccessFlags, dst: vk::AccessFlags) {
        let b = vk::ImageMemoryBarrier::default()
            .old_layout(from)
            .new_layout(to)
            .src_access_mask(src)
            .dst_access_mask(dst)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(image)
            .subresource_range(vk::ImageSubresourceRange { aspect_mask: vk::ImageAspectFlags::COLOR, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1 });
        // SAFETY: the command buffer is recording.
        unsafe {
            self.device.cmd_pipeline_barrier(self.cmd, vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::ALL_COMMANDS, vk::DependencyFlags::empty(), &[], &[], &[b]);
        }
    }

    /// Acquires the next swapchain image, recreating the swapchain when it is out of date.
    fn acquire(&mut self) -> Result<Option<usize>, String> {
        for _ in 0..2 {
            let s = self.surf.as_mut().unwrap();
            if s.images.is_empty() || s.extent.width == 0 {
                self.create_swapchain()?;
                if self.surf.as_ref().unwrap().images.is_empty() {
                    return Ok(None);
                }
                continue;
            }
            if s.acquire == vk::Semaphore::null() {
                // SAFETY: valid device.
                s.acquire = unsafe { self.device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) }.map_err(vkerr)?;
            }
            // SAFETY: valid swapchain and semaphore.
            match unsafe { s.swapchain_fn.acquire_next_image(s.swapchain, u64::MAX, s.acquire, vk::Fence::null()) } {
                Ok((i, _)) => return Ok(Some(i as usize)),
                Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => self.create_swapchain()?,
                Err(e) => return Err(vkerr(e)),
            }
        }
        Ok(None)
    }

    /// Submits the frame recorded so far and presents the front-buffer texture `front_obj` (frame number
    /// `frame`, a 0-based count of swaps). A frame that never drew shows the last front buffer, or black.
    pub fn present(&mut self, frame: u64, front_obj: u32) -> Result<(), String> {
        let dump = self.dump_dir.is_some() && self.dump_at.contains(&frame);
        let layers = vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, base_array_layer: 0, layer_count: 1 };

        // Acquire first (it is what paces a windowed run at the display rate).
        let mut target = None;
        if self.surf.is_some() {
            target = self.acquire()?;
        }
        // Software 60 Hz limiter on top of FIFO: some drivers/compositors do not block on present.
        let now = Instant::now();
        if self.deadline > now {
            std::thread::sleep(self.deadline - now);
        }
        self.deadline = self.deadline.max(now - Duration::from_millis(50)) + Duration::from_nanos(16_666_667);

        if crate::passes::active() {
            self.pass_flush();
        }
        self.ensure_recording()?;
        self.end_rendering();
        // The front buffer's header may alias the memory of the texture the game resolved into.
        let aliased = (front_obj != 0).then(|| crate::decode::read_texture_header(front_obj).base).and_then(|b| self.r.resolved_base.get(&b).copied());
        let front_obj = aliased.filter(|k| self.images.contains_key(k)).unwrap_or(front_obj);
        let key = if self.images.contains_key(&front_obj) {
            self.last_front = front_obj;
            front_obj
        } else {
            self.last_front
        };
        let src = if let Some(img) = self.images.get(&key).map(|i| i.image) {
            self.transition(key, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
            img
        } else {
            // Nothing was ever rendered: black.
            self.barrier(self.front, vk::ImageLayout::UNDEFINED, vk::ImageLayout::GENERAL, vk::AccessFlags::empty(), vk::AccessFlags::TRANSFER_WRITE);
            let sub = vk::ImageSubresourceRange { aspect_mask: vk::ImageAspectFlags::COLOR, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1 };
            // SAFETY: recording; front is in GENERAL.
            unsafe { self.device.cmd_clear_color_image(self.cmd, self.front, vk::ImageLayout::GENERAL, &vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] }, &[sub]) };
            self.barrier(self.front, vk::ImageLayout::GENERAL, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::TRANSFER_READ);
            self.front
        };
        let (sw, sh) = self.images.get(&key).map_or((WIDTH, HEIGHT), |i| (i.width, i.height));
        let src_layout = vk::ImageLayout::TRANSFER_SRC_OPTIMAL;
        if dump {
            let (buf, _) = self.readback.unwrap();
            let region = vk::BufferImageCopy::default().image_subresource(layers).image_extent(vk::Extent3D { width: sw.min(WIDTH), height: sh.min(HEIGHT), depth: 1 });
            // SAFETY: recording; sizes match the buffer.
            unsafe { self.device.cmd_copy_image_to_buffer(self.cmd, src, src_layout, buf, &[region]) };
        }
        let mut wait = Vec::new();
        let mut signal = Vec::new();
        if let (Some(i), Some(s)) = (target, self.surf.as_ref()) {
            let img = s.images[i];
            self.barrier(img, vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::AccessFlags::empty(), vk::AccessFlags::TRANSFER_WRITE);
            let blit = vk::ImageBlit {
                src_subresource: layers,
                src_offsets: [vk::Offset3D::default(), vk::Offset3D { x: sw as i32, y: sh as i32, z: 1 }],
                dst_subresource: layers,
                dst_offsets: [vk::Offset3D::default(), vk::Offset3D { x: s.extent.width as i32, y: s.extent.height as i32, z: 1 }],
            };
            // SAFETY: recording; both images are in the layouts given.
            unsafe { self.device.cmd_blit_image(self.cmd, src, src_layout, img, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[blit], vk::Filter::LINEAR) };
            self.barrier(img, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::PRESENT_SRC_KHR, vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::empty());
            wait.push(s.acquire);
            signal.push(s.done[i]);
        }
        let stages = [vk::PipelineStageFlags::TRANSFER];
        let cmds = [self.cmd];
        let submit = vk::SubmitInfo::default().command_buffers(&cmds).wait_semaphores(&wait).wait_dst_stage_mask(&stages[..wait.len()]).signal_semaphores(&signal);
        self.prof_stamp();
        // SAFETY: recorded command buffer, fence unsignalled.
        unsafe {
            self.device.end_command_buffer(self.cmd).map_err(vkerr)?;
            self.r.recording = false;
            self.device.queue_submit(self.queue, &[submit], self.fence).map_err(vkerr)?;
        }
        self.r.mark_submitted();
        if let (Some(i), Some(s)) = (target, self.surf.as_ref()) {
            let sc = [s.swapchain];
            let idx = [i as u32];
            let present = vk::PresentInfoKHR::default().wait_semaphores(&signal).swapchains(&sc).image_indices(&idx);
            // SAFETY: valid queue and swapchain.
            match unsafe { s.swapchain_fn.queue_present(self.queue, &present) } {
                Ok(_) => {}
                Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {}
                Err(e) => eprintln!("[gpu] present: {e:?}"),
            }
        }
        // SAFETY: wait for our own submission, then reset.
        let t0 = Instant::now();
        self.wait_all_submitted()?;
        crate::native::record_time("Present fence", t0);
        self.prof_report(frame);
        for g in self.garbage.drain(..) {
            g.destroy(&self.device);
        }
        self.evict_images();
        if frame.is_multiple_of(120) && std::env::var_os("WN_GPU_IMGSTAT").is_some() {
            let mut by: std::collections::BTreeMap<String, usize> = Default::default();
            for i in self.images.values() {
                *by.entry(format!("{}x{}x{} {:?} {:?}", i.width, i.height, i.depth, i.format, i.kind)).or_default() += 1;
            }
            let total: u64 = self.images.values().map(|i| i.bytes).sum();
            let mipped = self.images.values().filter(|i| i.levels > 1);
            eprintln!(
                "[gpu] stat frame {frame}: images {} pool {} memory {} MiB, {} with mips ({} MiB)",
                self.images.len(),
                self.pool.len(),
                total >> 20,
                mipped.clone().count(),
                mipped.map(|i| i.bytes).sum::<u64>() >> 20
            );
            for (k, n) in by.iter().filter(|(_, n)| **n > 8) {
                eprintln!("[gpu] stat   {n} x {k}");
            }
        }
        if dump {
            self.write_png(frame, sw.min(WIDTH), sh.min(HEIGHT), &format!("frame-{frame}"))?;
            // Debug: WN_DUMP_OBJS=0x1032f2c0,... (or `float`, `all`) also writes those images (`obj-<addr>-<frame>.png`).
            if let Ok(v) = std::env::var("WN_DUMP_OBJS") {
                // `all`: every single-sample 8-bit RGBA image of at least 160 pixels wide.
                let v = if v == "both" {
                    // `both`: the `float` and the `all` sets together.
                    let mut ks: Vec<u32> = self.images.iter().filter(|(_, i)| i.samples == 1 && i.width >= 40 && matches!(i.format, vk::Format::R16G16B16A16_SFLOAT | vk::Format::R32_SFLOAT)
                        || i.samples == 1 && i.width >= 160 && matches!(i.format, vk::Format::R8G8B8A8_UNORM | vk::Format::A2B10G10R10_UNORM_PACK32)).map(|(k, _)| *k).collect();
                    ks.sort_unstable();
                    ks.iter().map(|k| format!("{k:x}")).collect::<Vec<_>>().join(",")
                } else if v == "float" {
                    // Every single-sample float image: the statistics of the raw values are logged.
                    let mut ks: Vec<u32> = self.images.iter().filter(|(_, i)| i.samples == 1 && i.width >= 40 && matches!(i.format, vk::Format::R16G16B16A16_SFLOAT | vk::Format::R32_SFLOAT)).map(|(k, _)| *k).collect();
                    ks.sort_unstable();
                    ks.iter().map(|k| format!("{k:x}")).collect::<Vec<_>>().join(",")
                } else if v == "all" {
                    let mut ks: Vec<u32> = self.images.iter().filter(|(_, i)| i.samples == 1 && i.width >= 160 && matches!(i.format, vk::Format::R8G8B8A8_UNORM | vk::Format::A2B10G10R10_UNORM_PACK32)).map(|(k, _)| *k).collect();
                    ks.sort_unstable();
                    ks.iter().map(|k| format!("{k:x}")).collect::<Vec<_>>().join(",")
                } else {
                    v
                };
                for k in v.split(',').filter_map(|x| u32::from_str_radix(x.trim().trim_start_matches("0x"), 16).ok()) {
                    // A texture object that is only an alias of resolved memory: dump the image resolved there.
                    let k = if self.images.contains_key(&k) { k } else { self.r.resolved_base.get(&crate::decode::read_texture_header(k).base).copied().unwrap_or(k) };
                    if let Err(e) = self.dump_image(k, frame) {
                        eprintln!("[gpu] dump {k:#x}: {e}");
                    }
                }
            }
        }
        Ok(())
    }

    /// Copies image `key` to the readback buffer in its own submission and writes a PNG.
    pub(crate) fn dump_image(&mut self, key: u32, frame: u64) -> Result<(), String> {
        let Some((w, h)) = self.images.get(&key).map(|i| (i.width.min(WIDTH), i.height.min(HEIGHT))) else {
            return Err("no such image".into());
        };
        if self.images[&key].samples > 1 {
            return Err("multisampled surface (dump its resolve texture instead)".into());
        }
        self.ensure_recording()?;
        self.end_rendering();
        self.transition(key, vk::ImageLayout::TRANSFER_SRC_OPTIMAL);
        let layers = vk::ImageSubresourceLayers { aspect_mask: vk::ImageAspectFlags::COLOR, mip_level: 0, base_array_layer: 0, layer_count: 1 };
        let (buf, _) = self.readback.unwrap();
        let region = vk::BufferImageCopy::default().image_subresource(layers).image_extent(vk::Extent3D { width: w, height: h, depth: 1 });
        let cmds = [self.cmd];
        // SAFETY: recording; the image is in TRANSFER_SRC; we wait for the fence.
        unsafe {
            self.device.cmd_copy_image_to_buffer(self.cmd, self.images[&key].image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, buf, &[region]);
            self.device.end_command_buffer(self.cmd).map_err(vkerr)?;
            self.r.recording = false;
            self.device.queue_submit(self.queue, &[vk::SubmitInfo::default().command_buffers(&cmds)], self.fence).map_err(vkerr)?;
        }
        self.r.mark_submitted();
        self.wait_all_submitted()?;
        let n = format!("obj-{key:x}-{frame}");
        let fmt = self.images[&key].format;
        let texel = match fmt {
            vk::Format::R16G16B16A16_SFLOAT => 8,
            vk::Format::R32_SFLOAT => 4,
            _ => 0,
        };
        if texel == 0 {
            return self.write_png(frame, w, h, &n);
        }
        // Floating-point images: clamped to [0, 1] for the PNG, with the statistics of the raw values logged.
        let (_, p) = self.readback.unwrap();
        // SAFETY: the buffer is HOST_COHERENT, mapped for its whole size, and the copy has completed.
        let raw = unsafe { std::slice::from_raw_parts(p, (w * h) as usize * texel) };
        let half = |b: &[u8]| half_to_f32(u16::from_le_bytes([b[0], b[1]]));
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        let (mut mn, mut mx, mut sum) = ([f32::MAX; 4], [f32::MIN; 4], [0f64; 4]);
        for px in raw.chunks_exact(texel) {
            let v: [f32; 4] = if texel == 8 { [half(&px[0..2]), half(&px[2..4]), half(&px[4..6]), half(&px[6..8])] } else { let f = f32::from_le_bytes([px[0], px[1], px[2], px[3]]); [f, f, f, 1.0] };
            for c in 0..4 {
                mn[c] = mn[c].min(v[c]);
                mx[c] = mx[c].max(v[c]);
                sum[c] += f64::from(v[c]);
                rgba.push((v[c].clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
            }
        }
        let mean: Vec<f64> = sum.iter().map(|s| s / f64::from(w * h)).collect();
        eprintln!("[gpu] dump {key:#x} {fmt:?} {w}x{h}: min {mn:?} max {mx:?} mean {mean:.4?}");
        self.write_png_data(rgba, w, h, &n)
    }

    fn write_png(&self, _frame: u64, w: u32, h: u32, name: &str) -> Result<(), String> {
        let (_, p) = self.readback.unwrap();
        // SAFETY: the buffer is HOST_COHERENT, mapped for its whole size, and the copy has completed.
        let data = unsafe { std::slice::from_raw_parts(p, (w * h * 4) as usize) }.to_vec();
        self.write_png_data(data, w, h, name)
    }

    pub(crate) fn write_png_data(&self, mut data: Vec<u8>, w: u32, h: u32, name: &str) -> Result<(), String> {
        // The display ignores alpha: dumps show what the TV would.
        data.as_chunks_mut::<4>().0.iter_mut().for_each(|px| px[3] = 255);
        let path = self.dump_dir.as_ref().unwrap().join(format!("{name}.png"));
        let file = std::fs::File::create(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header().map_err(|e| e.to_string())?;
        w.write_image_data(&data).map_err(|e| e.to_string())?;
        eprintln!("[gpu] dumped {}", path.display());
        Ok(())
    }
}

/// IEEE half to single precision.
pub(crate) fn half_to_f32(h: u16) -> f32 {
    let (s, e, m) = (u32::from(h >> 15), u32::from((h >> 10) & 31), u32::from(h & 0x3ff));
    let sign = if s == 1 { -1.0 } else { 1.0 };
    match e {
        0 => sign * m as f32 * 2f32.powi(-24),
        31 => if m == 0 { sign * f32::INFINITY } else { f32::NAN },
        _ => sign * (1.0 + m as f32 / 1024.0) * 2f32.powi(e as i32 - 15),
    }
}

fn create_surface(entry: &Entry, instance: &Instance, h: WindowHandles) -> Result<(khr::surface::Instance, vk::SurfaceKHR), String> {
    // SAFETY: the handles come from a live window of the launcher.
    let surface = unsafe {
        match (h.display, h.window) {
            (RawDisplayHandle::Wayland(d), RawWindowHandle::Wayland(w)) => khr::wayland_surface::Instance::new(entry, instance)
                .create_wayland_surface(&vk::WaylandSurfaceCreateInfoKHR::default().display(d.display.as_ptr()).surface(w.surface.as_ptr()), None),
            (RawDisplayHandle::Xlib(d), RawWindowHandle::Xlib(w)) => khr::xlib_surface::Instance::new(entry, instance).create_xlib_surface(
                &vk::XlibSurfaceCreateInfoKHR::default().dpy(d.display.ok_or("no X display")?.as_ptr().cast()).window(w.window),
                None,
            ),
            (RawDisplayHandle::Xcb(d), RawWindowHandle::Xcb(w)) => khr::xcb_surface::Instance::new(entry, instance).create_xcb_surface(
                &vk::XcbSurfaceCreateInfoKHR::default().connection(d.connection.ok_or("no xcb connection")?.as_ptr()).window(w.window.get()),
                None,
            ),
            _ => return Err("window and display handles do not match".into()),
        }
    }
    .map_err(vkerr)?;
    Ok((khr::surface::Instance::new(entry, instance), surface))
}
