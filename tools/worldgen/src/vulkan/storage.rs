use std::{mem, ptr};

use crate::Result;
use ash::{Device, vk};

#[derive(Default)]
pub(super) struct Storage {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    capacity: u64,
}

impl Storage {
    pub(super) fn upload(
        &mut self,
        device: &Device,
        properties: &vk::PhysicalDeviceMemoryProperties,
        words: &[u32],
    ) -> Result<vk::DescriptorBufferInfo> {
        let size = mem::size_of_val(words) as u64;
        if size > self.capacity {
            self.destroy(device);
            let info = vk::BufferCreateInfo::default()
                .size(size)
                .usage(vk::BufferUsageFlags::STORAGE_BUFFER)
                .sharing_mode(vk::SharingMode::EXCLUSIVE);
            // SAFETY: this buffer belongs to the same device. Allocate its full
            // requirements at offset zero, with no overlapping bindings.
            unsafe {
                self.buffer = device.create_buffer(&info, None)?;
                let requirements = device.get_buffer_memory_requirements(self.buffer);
                let host =
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
                let (index, _) = properties
                    .memory_types_as_slice()
                    .iter()
                    .enumerate()
                    .find(|(index, ty)| {
                        requirements.memory_type_bits & (1 << index) != 0
                            && ty.property_flags.contains(host)
                    })
                    .ok_or("no coherent host-visible storage memory")?;
                let allocate = vk::MemoryAllocateInfo::default()
                    .allocation_size(requirements.size)
                    .memory_type_index(index as u32);
                self.memory = device.allocate_memory(&allocate, None)?;
                device.bind_buffer_memory(self.buffer, self.memory, 0)?;
            };
            self.capacity = size;
        }
        // SAFETY: the bounded slice fits this allocation, and there is no
        // submission in flight. Initialize even output words before dispatch.
        unsafe {
            let mapped = device.map_memory(self.memory, 0, size, vk::MemoryMapFlags::empty())?;
            ptr::copy_nonoverlapping(words.as_ptr(), mapped.cast(), words.len());
            device.unmap_memory(self.memory);
        };
        Ok(vk::DescriptorBufferInfo::default()
            .buffer(self.buffer)
            .range(size))
    }

    pub(super) fn read(&self, device: &Device, words: &mut [u32]) -> Result<()> {
        let size = mem::size_of_val(words) as u64;
        if size > self.capacity {
            return Err("readback exceeds storage buffer".into());
        }
        // SAFETY: the caller has waited on the fence after the host-read
        // barrier. The coherent allocation was initialized before submission.
        unsafe {
            let mapped = device.map_memory(self.memory, 0, size, vk::MemoryMapFlags::empty())?;
            ptr::copy_nonoverlapping(mapped.cast(), words.as_mut_ptr(), words.len());
            device.unmap_memory(self.memory);
        };
        Ok(())
    }

    pub(super) fn destroy(&mut self, device: &Device) {
        // SAFETY: no active command uses this allocation. Neither handle is
        // shared, and null handles after partial initialization are allowed.
        unsafe {
            device.destroy_buffer(self.buffer, None);
            device.free_memory(self.memory, None);
        };
        *self = Self::default();
    }
}
