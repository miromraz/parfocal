use crate::gpu::{vk_err, Gpu, DMA};
use ash::vk;
use parfocal_v4l2::DmaBuf;
use std::io::{Error, Result};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;

// A seekable fd can report a plausible size without being external memory.
// Validate it before handing it to Vulkan, even on kernels without sync files.
pub fn check_dma(fd: BorrowedFd<'_>) -> Result<()> {
    const DMA_BUF_MAGIC: libc::c_long = 0x444d4142; // linux/magic.h
    let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the fd is open and fstatfs initialises the structure on success.
    unsafe {
        if libc::fstatfs(fd.as_raw_fd(), fs.as_mut_ptr()) < 0 {
            return Err(Error::last_os_error());
        }
        if fs.assume_init().f_type != DMA_BUF_MAGIC {
            return Err(Error::other("expected a DMA-BUF descriptor"));
        }
    }
    Ok(())
}

pub enum Memory<'a> {
    Host,
    Import(&'a DmaBuf),
    Export,
}

pub struct Buffer {
    dev: ash::Device,
    pub handle: vk::Buffer,
    memory: vk::DeviceMemory,
    size: usize,
    pub dma: Option<DmaBuf>,
    pub id: Option<(u64, u64)>,
}

impl Buffer {
    pub fn new(gpu: &Gpu, size: usize, kind: Memory<'_>) -> Result<Self> {
        let size = size.next_multiple_of(4);
        if size == 0 {
            return Err(Error::other("empty Vulkan buffer"));
        }
        if size > gpu.max_range as usize {
            return Err(Error::other(format!(
                "{} storage buffer limit is {} bytes, requested {size} bytes",
                gpu.name, gpu.max_range
            )));
        }
        let d = &gpu.dev;
        let mut external = vk::ExternalMemoryBufferCreateInfo::default().handle_types(DMA);
        let mut usage = vk::BufferUsageFlags::STORAGE_BUFFER;
        if matches!(kind, Memory::Host) {
            usage |= vk::BufferUsageFlags::TRANSFER_DST;
        }
        let mut info = vk::BufferCreateInfo::default().size(size as u64).usage(usage);
        if !matches!(kind, Memory::Host) {
            info = info.push_next(&mut external);
        }
        // SAFETY: the size is checked above and the advertised DMA-BUF usage is storage.
        let handle = unsafe { d.create_buffer(&info, None) }.map_err(vk_err)?;
        let mut b = Self { dev: d.clone(), handle, memory: Default::default(), size, dma: None, id: None };
        // SAFETY: handle was created on d.
        let req = unsafe { d.get_buffer_memory_requirements(handle) };
        let mut bits = req.memory_type_bits;
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(handle);
        let mut alloc = vk::MemoryAllocateInfo::default().allocation_size(req.size).push_next(&mut dedicated);
        let mut import = vk::ImportMemoryFdInfoKHR::default().handle_type(DMA);
        let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(DMA);
        let mut duplicate = None;
        let mut required = vk::MemoryPropertyFlags::empty();
        match kind {
            Memory::Host => required = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            Memory::Import(buf) => {
                check_dma(buf.as_fd())?;
                if (buf.size() as u64) < req.size {
                    return Err(Error::other(format!("DMA-BUF has {} bytes, Vulkan needs {}", buf.size(), req.size)));
                }
                let fd = buf.as_fd().try_clone_to_owned()?;
                let mut props = vk::MemoryFdPropertiesKHR::default();
                let ext = gpu.memory_fd.as_ref().ok_or_else(|| Error::other("DMA-BUF import unavailable"))?;
                // SAFETY: query borrows the open descriptor and fills the supplied structure.
                unsafe { ext.get_memory_fd_properties(DMA, fd.as_raw_fd(), &mut props) }.map_err(vk_err)?;
                bits &= props.memory_type_bits;
                import.fd = fd.as_raw_fd();
                alloc = alloc.push_next(&mut import);
                duplicate = Some(fd);
                b.dma = Some(buf.try_clone()?);
            }
            Memory::Export => {
                if !gpu.can_export {
                    return Err(Error::other("Vulkan driver cannot export storage buffers as DMA-BUF"));
                }
                alloc = alloc.push_next(&mut export);
            }
        }
        let types = &gpu.memory;
        alloc.memory_type_index = (0..types.memory_type_count)
            .find(|&i| bits & (1 << i) != 0 && types.memory_types[i as usize].property_flags.contains(required))
            .ok_or_else(|| Error::other("no compatible Vulkan buffer memory type"))?;
        // SAFETY: the dedicated allocation satisfies the buffer and external handle requirements.
        b.memory = unsafe { d.allocate_memory(&alloc, None) }.map_err(vk_err)?;
        if let Some(fd) = duplicate {
            // Vulkan owns the duplicate only after successful allocation.
            let _ = fd.into_raw_fd();
        }
        // SAFETY: one allocation per buffer, bound at aligned offset zero.
        unsafe { d.bind_buffer_memory(handle, b.memory, 0) }.map_err(vk_err)?;
        if matches!(kind, Memory::Export) {
            let info = vk::MemoryGetFdInfoKHR::default().memory(b.memory).handle_type(DMA);
            // SAFETY: the allocation was created for DMA-BUF export. Success returns a new fd.
            let fd =
                unsafe { OwnedFd::from_raw_fd(gpu.memory_fd.as_ref().unwrap().get_memory_fd(&info).map_err(vk_err)?) };
            b.dma = Some(DmaBuf::from_fd(fd)?);
        }
        if let Some(dma) = &b.dma {
            let meta = std::fs::File::from(dma.as_fd().try_clone_to_owned()?).metadata()?;
            b.id = Some((meta.dev(), meta.ino()));
        }
        Ok(b)
    }

    pub fn write(&mut self, data: &[u8]) -> Result<()> {
        assert!(self.dma.is_none() && data.len() <= self.size);
        // SAFETY: only used for private coherent allocations while idle, within the mapped range.
        unsafe {
            let ptr =
                self.dev.map_memory(self.memory, 0, self.size as u64, vk::MemoryMapFlags::empty()).map_err(vk_err)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr.cast(), data.len());
            self.dev.unmap_memory(self.memory);
        }
        Ok(())
    }

    pub fn read(&self, out: &mut [u32]) -> Result<()> {
        assert!(self.dma.is_none() && size_of_val(out) <= self.size);
        // SAFETY: coherent host memory, mapped only after the host barrier and slot fence.
        // Vulkan's mapping is aligned for u32. The destination is a separate allocation.
        unsafe {
            let ptr =
                self.dev.map_memory(self.memory, 0, self.size as u64, vk::MemoryMapFlags::empty()).map_err(vk_err)?;
            std::ptr::copy_nonoverlapping(ptr.cast(), out.as_mut_ptr(), out.len());
            self.dev.unmap_memory(self.memory);
        }
        Ok(())
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // SAFETY: the device outlives every buffer. No pending submission uses it.
        unsafe {
            self.dev.destroy_buffer(self.handle, None);
            self.dev.free_memory(self.memory, None);
        }
    }
}
