//! Vulkan objects shared by both in-flight frames.

use ash::{ext, khr, vk, Entry};
use std::ffi::CStr;
use std::io::{Cursor, Error, Result};

pub const DMA: vk::ExternalMemoryHandleTypeFlags = vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT;
pub const SYNC: vk::ExternalSemaphoreHandleTypeFlags = vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD;
pub const COMPUTE: vk::ShaderStageFlags = vk::ShaderStageFlags::COMPUTE;
pub const STORAGE: vk::DescriptorType = vk::DescriptorType::STORAGE_BUFFER;
pub const SLOTS: u32 = 2;

pub fn vk_err(e: vk::Result) -> Error {
    Error::other(format!("Vulkan: {e:?}"))
}

struct Instance {
    _entry: Entry,
    handle: ash::Instance,
}

impl Drop for Instance {
    fn drop(&mut self) {
        // SAFETY: the device and all children were destroyed before the instance.
        unsafe { self.handle.destroy_instance(None) };
    }
}

pub struct Gpu {
    _instance: Instance,
    pub name: String,
    pub dev: ash::Device,
    pub memory: vk::PhysicalDeviceMemoryProperties,
    pub max_range: u32,
    pub memory_fd: Option<khr::external_memory_fd::Device>,
    pub can_export: bool,
    pub sync_fd: Option<khr::external_semaphore_fd::Device>,
    pub family: u32,
    pub foreign: u32,
    pub timestamp_bits: u32,
    pub period: f32,
    pub commands: vk::CommandPool,
    pub descriptors: vk::DescriptorPool,
    pub bindings: vk::DescriptorSetLayout,
    pub layout: vk::PipelineLayout,
    // Five packings, Bayer or mono. Compile only the formats used.
    raw: [[[vk::Pipeline; 5]; 10]; 2],
    stats: [vk::Pipeline; 10],
    pub convert: vk::Pipeline,
}

impl Gpu {
    pub fn open(require_dma: bool) -> Result<Self> {
        // SAFETY: Vulkan's loader stays loaded for the entire instance lifetime.
        let entry = unsafe { Entry::load() }.map_err(|e| Error::other(format!("cannot load Vulkan 1.1: {e}")))?;
        let app = vk::ApplicationInfo::default().application_name(c"parfocal").api_version(vk::API_VERSION_1_1);
        // SAFETY: application metadata lives through create_instance.
        let handle = unsafe { entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None) }
            .map_err(|e| Error::other(format!("cannot initialize Vulkan 1.1 compute: {e:?}")))?;
        let instance = Instance { _entry: entry, handle };
        let api = &instance.handle;
        // SAFETY: all queried physical devices belong to this live instance.
        let mut devices = unsafe { api.enumerate_physical_devices() }.map_err(vk_err)?;
        devices.sort_by_key(|&gpu| {
            // SAFETY: gpu was just enumerated on api.
            let props = unsafe { api.get_physical_device_properties(gpu) };
            props.device_type == vk::PhysicalDeviceType::CPU
        });
        if devices.is_empty() {
            return Err(Error::other("no Vulkan devices, need Vulkan 1.1 compute"));
        }
        let mut issues = Vec::new();
        for gpu in devices {
            // SAFETY: all property queries use a physical device of api.
            let (props, queues, extensions) = unsafe {
                (
                    api.get_physical_device_properties(gpu),
                    api.get_physical_device_queue_family_properties(gpu),
                    api.enumerate_device_extension_properties(gpu).map_err(vk_err)?,
                )
            };
            let name = props.device_name_as_c_str().map_err(Error::other)?.to_string_lossy().into_owned();
            let has = |n: &CStr| extensions.iter().any(|e| e.extension_name_as_c_str() == Ok(n));
            let Some(family) = queues.iter().position(|q| q.queue_flags.contains(vk::QueueFlags::COMPUTE)) else {
                issues.push(format!("{name} has no compute queue"));
                continue;
            };
            if props.api_version < vk::API_VERSION_1_1 {
                issues.push(format!("{name} needs Vulkan 1.1"));
                continue;
            }
            let mut enabled = Vec::new();
            let mut can_export = false;
            if require_dma {
                let dma_extensions = [khr::external_memory_fd::NAME, ext::external_memory_dma_buf::NAME];
                if let Some(missing) = dma_extensions.iter().find(|s| !has(s)) {
                    issues.push(format!("{name} lacks {}", missing.to_string_lossy()));
                    continue;
                }
                let mut support = vk::ExternalBufferProperties::default();
                let info = vk::PhysicalDeviceExternalBufferInfo::default()
                    .usage(vk::BufferUsageFlags::STORAGE_BUFFER)
                    .handle_type(DMA);
                // SAFETY: Vulkan 1.1 query with a single advertised handle type.
                unsafe { api.get_physical_device_external_buffer_properties(gpu, &info, &mut support) };
                let features = support.external_memory_properties.external_memory_features;
                if !features.contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE) {
                    issues.push(format!("{name} cannot import DMA-BUF storage buffers"));
                    continue;
                }
                can_export = features.contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE);
                enabled.extend(dma_extensions.map(CStr::as_ptr));
            }
            let foreign = if require_dma && has(ext::queue_family_foreign::NAME) {
                enabled.push(ext::queue_family_foreign::NAME.as_ptr());
                vk::QUEUE_FAMILY_FOREIGN_EXT
            } else {
                vk::QUEUE_FAMILY_EXTERNAL
            };
            let mut sync = vk::ExternalSemaphoreProperties::default();
            if require_dma && has(khr::external_semaphore_fd::NAME) {
                let info = vk::PhysicalDeviceExternalSemaphoreInfo::default().handle_type(SYNC);
                // SAFETY: Vulkan 1.1 query for a binary sync-file semaphore.
                unsafe { api.get_physical_device_external_semaphore_properties(gpu, &info, &mut sync) };
            }
            let sync_supported = sync.external_semaphore_features.contains(
                vk::ExternalSemaphoreFeatureFlags::IMPORTABLE | vk::ExternalSemaphoreFeatureFlags::EXPORTABLE,
            );
            if sync_supported {
                enabled.push(khr::external_semaphore_fd::NAME.as_ptr());
            }
            let queue =
                [vk::DeviceQueueCreateInfo::default().queue_family_index(family as u32).queue_priorities(&[1.])];
            let info = vk::DeviceCreateInfo::default().queue_create_infos(&queue).enabled_extension_names(&enabled);
            // SAFETY: this queue exists and all enabled extensions were advertised.
            let dev = match unsafe { api.create_device(gpu, &info, None) } {
                Ok(dev) => dev,
                Err(e) => {
                    issues.push(format!("{name} device creation: {e:?}"));
                    continue;
                }
            };
            let mut result = Self {
                name,
                memory_fd: require_dma.then(|| khr::external_memory_fd::Device::new(api, &dev)),
                sync_fd: sync_supported.then(|| khr::external_semaphore_fd::Device::new(api, &dev)),
                // SAFETY: gpu belongs to api.
                memory: unsafe { api.get_physical_device_memory_properties(gpu) },
                _instance: instance,
                dev,
                max_range: props.limits.max_storage_buffer_range,
                can_export,
                family: family as u32,
                foreign,
                timestamp_bits: queues[family].timestamp_valid_bits,
                period: props.limits.timestamp_period,
                commands: Default::default(),
                descriptors: Default::default(),
                bindings: Default::default(),
                layout: Default::default(),
                raw: Default::default(),
                stats: Default::default(),
                convert: Default::default(),
            };
            result.init().map_err(vk_err)?;
            return Ok(result);
        }
        Err(Error::other(format!("no suitable Vulkan compute device: {}", issues.join(", "))))
    }

    fn init(&mut self) -> std::result::Result<(), vk::Result> {
        let d = &self.dev;
        let pool = vk::CommandPoolCreateInfo::default()
            .queue_family_index(self.family)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        let bindings = [0, 1, 2, 3].map(|i| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(i)
                .descriptor_type(STORAGE)
                .descriptor_count(1)
                .stage_flags(COMPUTE)
        });
        let sizes = [vk::DescriptorPoolSize::default().ty(STORAGE).descriptor_count(4 * SLOTS)];
        let range = [vk::PushConstantRange::default().stage_flags(COMPUTE).size(128)];
        // SAFETY: device creation checked the family. Arrays live through the calls,
        // and four storage buffers and 128 push bytes fit Vulkan's minimum limits.
        unsafe {
            self.commands = d.create_command_pool(&pool, None)?;
            self.bindings = d.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )?;
            self.descriptors = d.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default().max_sets(SLOTS).pool_sizes(&sizes),
                None,
            )?;
            self.layout = d.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default().set_layouts(&[self.bindings]).push_constant_ranges(&range),
                None,
            )?;
        }
        self.convert = self.pipeline(include_bytes!("../shaders/convert.spv"), 0, 0, false)?;
        for mode in 0..5 {
            self.raw_pipelines(0, mode, false)?;
        }
        Ok(())
    }

    pub fn raw_pipelines(
        &mut self,
        format: u32,
        mode: usize,
        filter: bool,
    ) -> std::result::Result<(vk::Pipeline, vk::Pipeline), vk::Result> {
        let i = format as usize;
        let f = usize::from(filter);
        if self.stats[i] == vk::Pipeline::null() {
            self.stats[i] = self.pipeline(include_bytes!("../shaders/stats.spv"), 0, format, false)?;
        }
        if self.raw[f][i][mode] == vk::Pipeline::null() {
            self.raw[f][i][mode] = self.pipeline(include_bytes!("../shaders/isp.spv"), mode as u32, format, filter)?;
        }
        Ok((self.stats[i], self.raw[f][i][mode]))
    }

    fn pipeline(
        &self,
        bytes: &[u8],
        mode: u32,
        format: u32,
        filter: bool,
    ) -> std::result::Result<vk::Pipeline, vk::Result> {
        let code = ash::util::read_spv(&mut Cursor::new(bytes)).map_err(|_| vk::Result::ERROR_INITIALIZATION_FAILED)?;
        let entries = [0, 1, 2].map(|i| vk::SpecializationMapEntry::default().constant_id(i).offset(i * 4).size(4));
        let data = [mode.to_ne_bytes(), format.to_ne_bytes(), u32::from(filter).to_ne_bytes()];
        let spec = vk::SpecializationInfo::default().map_entries(&entries).data(data.as_flattened());
        // SAFETY: checked-in modules match layout. Vulkan ignores unused specialization IDs.
        unsafe {
            let shader = self.dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)?;
            let stage = vk::PipelineShaderStageCreateInfo::default()
                .module(shader)
                .name(c"main")
                .stage(COMPUTE)
                .specialization_info(&spec);
            let info = vk::ComputePipelineCreateInfo::default().layout(self.layout).stage(stage);
            let result = self.dev.create_compute_pipelines(vk::PipelineCache::null(), &[info], None);
            self.dev.destroy_shader_module(shader, None);
            result.map(|v| v[0]).map_err(|(_, e)| e)
        }
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        // SAFETY: VulkanIsp drains the queue and drops buffers first. During
        // initialisation there are no submissions. Vulkan allows null handles.
        unsafe {
            let d = &self.dev;
            d.destroy_command_pool(self.commands, None);
            d.destroy_descriptor_pool(self.descriptors, None);
            for p in self.raw.into_iter().flatten().flatten().chain([self.convert]).chain(self.stats) {
                d.destroy_pipeline(p, None);
            }
            d.destroy_pipeline_layout(self.layout, None);
            d.destroy_descriptor_set_layout(self.bindings, None);
            d.destroy_device(None);
        }
    }
}
