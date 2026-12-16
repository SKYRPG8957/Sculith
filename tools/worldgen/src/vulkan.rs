//! A synchronous, developer-only Vulkan 1.0 adapter for the density shader.
//! Every submission is complete before any descriptor or buffer is reused.
use std::error::Error;

use ash::{Device, Entry, vk};
use sculith_util::noise::gpu_interpolation::{
    DENSITY_UNWRITTEN_BITS, DensityGpuBatch, DensityProbeError,
};

use crate::Result;

mod storage;
use storage::Storage;

struct Instance {
    _loader: Entry,
    raw: ash::Instance,
}

impl Drop for Instance {
    fn drop(&mut self) {
        // SAFETY: the device is destroyed first and the loader is still alive.
        unsafe { self.raw.destroy_instance(None) };
    }
}

#[derive(Default)]
struct Resources {
    shader: vk::ShaderModule,
    bindings: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    pool: vk::DescriptorPool,
    set: vk::DescriptorSet,
    commands: vk::CommandPool,
    command: vk::CommandBuffer,
    fence: vk::Fence,
    input: Storage,
    output: Storage,
}

pub struct Vulkan {
    instance: Option<Instance>,
    device: Device,
    queue: vk::Queue,
    family: u32,
    memory: vk::PhysicalDeviceMemoryProperties,
    resources: Resources,
    pending: bool,
    pub name: String,
    pub kind: &'static str,
    pub driver_version: u32,
}

impl Vulkan {
    pub fn open(software: bool) -> Result<Self> {
        // SAFETY: explicitly invoked developer tool using the system loader.
        // Instance owns the loader for the lifetime of all Vulkan handles.
        let instance = unsafe {
            let entry = Entry::load()?;
            let raw = entry.create_instance(&vk::InstanceCreateInfo::default(), None)?;
            Instance {
                _loader: entry,
                raw,
            }
        };
        let raw = &instance.raw;
        // SAFETY: enumerate and select only devices and compute queues returned
        // by this instance. The priority slice lives through device creation.
        unsafe {
            for physical in raw.enumerate_physical_devices()? {
                let properties = raw.get_physical_device_properties(physical);
                let kind = match (properties.device_type, software) {
                    (vk::PhysicalDeviceType::CPU, true) => "cpu",
                    (vk::PhysicalDeviceType::DISCRETE_GPU, false) => "discrete_gpu",
                    (vk::PhysicalDeviceType::INTEGRATED_GPU, false) => "integrated_gpu",
                    _ => continue,
                };
                let families = raw.get_physical_device_queue_family_properties(physical);
                let Some(family) = families.iter().position(|queue| {
                    queue.queue_count > 0 && queue.queue_flags.contains(vk::QueueFlags::COMPUTE)
                }) else {
                    continue;
                };
                let family = family as u32;
                let queues = [vk::DeviceQueueCreateInfo::default()
                    .queue_family_index(family)
                    .queue_priorities(&[1.0])];
                let info = vk::DeviceCreateInfo::default().queue_create_infos(&queues);
                let name = properties
                    .device_name_as_c_str()?
                    .to_string_lossy()
                    .into_owned();
                let memory = raw.get_physical_device_memory_properties(physical);
                let device = raw.create_device(physical, &info, None)?;
                return Ok(Self {
                    instance: Some(instance),
                    queue: device.get_device_queue(family, 0),
                    device,
                    family,
                    memory,
                    kind,
                    name,
                    driver_version: properties.driver_version,
                    resources: Resources::default(),
                    pending: false,
                });
            }
        }
        Err(if software {
            "no CPU Vulkan compute device"
        } else {
            "no discrete or integrated Vulkan compute device"
        }
        .into())
    }

    pub fn prepare(&mut self, code: &[u32]) -> Result<()> {
        let r = &mut self.resources;
        let d = &self.device;
        let shader = vk::ShaderModuleCreateInfo::default().code(code);
        let bindings = [0, 1].map(|index| {
            vk::DescriptorSetLayoutBinding::default()
                .binding(index)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE)
        });
        let descriptors = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
        let push = [vk::PushConstantRange::default()
            .size(20)
            .stage_flags(vk::ShaderStageFlags::COMPUTE)];
        // SAFETY: only the freshly compiled, ABI-checked repository shader is
        // used. Every handle is recorded immediately for partial-failure cleanup.
        unsafe {
            r.shader = d.create_shader_module(&shader, None)?;
            r.bindings = d.create_descriptor_set_layout(&descriptors, None)?;
            let sets = [r.bindings];
            let layout = vk::PipelineLayoutCreateInfo::default()
                .set_layouts(&sets)
                .push_constant_ranges(&push);
            r.layout = d.create_pipeline_layout(&layout, None)?;
            let stage = vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::COMPUTE)
                .module(r.shader)
                .name(c"main");
            let pipeline = vk::ComputePipelineCreateInfo::default()
                .stage(stage)
                .layout(r.layout);
            r.pipeline =
                match d.create_compute_pipelines(vk::PipelineCache::null(), &[pipeline], None) {
                    Ok(pipelines) => pipelines[0],
                    Err((pipelines, error)) => {
                        for handle in pipelines {
                            d.destroy_pipeline(handle, None);
                        }
                        return Err(error.into());
                    }
                };
            let sizes = [vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(2)];
            let pool = vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&sizes);
            r.pool = d.create_descriptor_pool(&pool, None)?;
            let allocate = vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(r.pool)
                .set_layouts(&sets);
            r.set = d.allocate_descriptor_sets(&allocate)?[0];
            let commands = vk::CommandPoolCreateInfo::default().queue_family_index(self.family);
            r.commands = d.create_command_pool(&commands, None)?;
            let command = vk::CommandBufferAllocateInfo::default()
                .command_pool(r.commands)
                .level(vk::CommandBufferLevel::PRIMARY)
                .command_buffer_count(1);
            r.command = d.allocate_command_buffers(&command)?[0];
            r.fence = d.create_fence(&vk::FenceCreateInfo::default(), None)?;
        };
        Ok(())
    }

    pub fn probe(
        &mut self,
        batch: &DensityGpuBatch,
        cpu: &[f32],
    ) -> std::result::Result<(), DensityProbeError<Box<dyn Error>>> {
        batch.probe(cpu, |batch| self.dispatch(batch))
    }

    fn dispatch(&mut self, batch: &DensityGpuBatch) -> Result<Vec<u32>> {
        let d = &self.device;
        let r = &mut self.resources;
        if self.pending || r.fence == vk::Fence::null() {
            return Err("Vulkan probe is not ready".into());
        }
        let mut output = vec![DENSITY_UNWRITTEN_BITS; batch.output_words()];
        let constants = batch.constants();
        let bytes = constants.map(u32::to_ne_bytes);
        // SAFETY: the previous fence was waited on before returning. No other
        // thread can use this queue or reset its pool during a mutable borrow.
        unsafe {
            d.reset_command_pool(r.commands, vk::CommandPoolResetFlags::empty())?;
            d.reset_fences(&[r.fence])?;
        };
        let input_info = [r.input.upload(d, &self.memory, batch.cell_words())?];
        let output_info = [r.output.upload(d, &self.memory, &output)?];
        let write = vk::WriteDescriptorSet::default()
            .dst_set(r.set)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER);
        let writes = [
            write.dst_binding(0).buffer_info(&input_info),
            write.dst_binding(1).buffer_info(&output_info),
        ];
        let begin = vk::CommandBufferBeginInfo::default()
            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
        let barrier = vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::SHADER_WRITE)
            .dst_access_mask(vk::AccessFlags::HOST_READ);
        let cmd = r.command;
        // SAFETY: the batch constructor bounds the two buffer ranges and all
        // shader indices. Submission makes coherent host uploads visible.
        // Wait for both completion and shader-to-host visibility before copying.
        unsafe {
            d.update_descriptor_sets(&writes, &[]);
            d.begin_command_buffer(cmd, &begin)?;
            d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, r.pipeline);
            d.cmd_bind_descriptor_sets(
                cmd,
                vk::PipelineBindPoint::COMPUTE,
                r.layout,
                0,
                &[r.set],
                &[],
            );
            d.cmd_push_constants(
                cmd,
                r.layout,
                vk::ShaderStageFlags::COMPUTE,
                0,
                bytes.as_flattened(),
            );
            d.cmd_dispatch(cmd, constants[2], 1, 1);
            d.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &[barrier],
                &[],
                &[],
            );
            d.end_command_buffer(cmd)?;
            let commands = [cmd];
            let submit = vk::SubmitInfo::default().command_buffers(&commands);
            d.queue_submit(self.queue, &[submit], r.fence)?;
            self.pending = true;
            d.wait_for_fences(&[r.fence], true, 5_000_000_000)?;
            self.pending = false;
        };
        r.output.read(d, &mut output)?;
        Ok(output)
    }
}

impl Drop for Vulkan {
    fn drop(&mut self) {
        if self.pending {
            // A failed or timed-out fence may still own every object. This
            // one-shot process exits on the first error. Leave cleanup to the
            // OS rather than unload the driver or free buffers still in use.
            std::mem::forget(self.instance.take());
            return;
        }
        let r = &mut self.resources;
        let d = &self.device;
        // SAFETY: nothing is in flight. Vulkan permits null destruction handles
        // so the same path handles failures partway through initialization.
        unsafe {
            d.destroy_fence(r.fence, None);
            d.destroy_command_pool(r.commands, None);
            d.destroy_descriptor_pool(r.pool, None);
            d.destroy_pipeline(r.pipeline, None);
            d.destroy_pipeline_layout(r.layout, None);
            d.destroy_descriptor_set_layout(r.bindings, None);
            d.destroy_shader_module(r.shader, None);
            r.input.destroy(d);
            r.output.destroy(d);
            d.destroy_device(None);
        }
    }
}
