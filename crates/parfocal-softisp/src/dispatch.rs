use crate::buffer::{Buffer, Memory};
use crate::gpu::{vk_err, Gpu, COMPUTE, STORAGE};
use crate::sync::Sync;
use crate::Demosaic;
use ash::vk::{self, AccessFlags as Access, PipelineStageFlags as Stage};
use parfocal_3a::FrameStats;
use parfocal_v4l2::Rect;
use std::io::Result;

const COUNTERS: usize = 256 + 6;

pub struct Dispatch<'a> {
    pub images: [&'a Buffer; 2],
    pub grid: &'a Buffer,
    pub params: [[u32; 4]; 8],
    pub demosaic: Demosaic,
    pub noise: [f32; 2],
    pub meter: Option<Rect>,
    pub processed: bool,
}

fn meter_window([x, y, w, h]: [u32; 4], r: Rect) -> Option<[u32; 4]> {
    let clip = |start: i32, len: u32, origin: u32, span: u32| {
        let left = i64::from(start).max(i64::from(origin));
        let right = (i64::from(start) + i64::from(len)).min(i64::from(origin + span));
        (right - left >= 32).then_some((left as u32, (right - left) as u32))
    };
    let (left, width) = clip(r.left, r.width, x, w)?;
    let (top, height) = clip(r.top, r.height, y, h)?;
    Some([left, top, width, height])
}

pub struct Slot {
    dev: ash::Device,
    command: vk::CommandBuffer,
    set: vk::DescriptorSet,
    fence: vk::Fence,
    queries: vk::QueryPool,
    meter: Buffer,
}

impl Slot {
    pub fn new(gpu: &Gpu) -> Result<Self> {
        let d = &gpu.dev;
        let mut slot = Self {
            dev: d.clone(),
            command: Default::default(),
            set: Default::default(),
            fence: Default::default(),
            queries: Default::default(),
            meter: Buffer::new(gpu, COUNTERS * 4, Memory::Host)?,
        };
        // SAFETY: the two pools have space for both slots. Pools own the command
        // buffers and sets. The slot owns its own fence and optional query pool.
        unsafe {
            slot.command = d
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default().command_pool(gpu.commands).command_buffer_count(1),
                )
                .map_err(vk_err)?[0];
            slot.set = d
                .allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(gpu.descriptors)
                        .set_layouts(&[gpu.bindings]),
                )
                .map_err(vk_err)?[0];
            slot.fence = d.create_fence(&vk::FenceCreateInfo::default(), None).map_err(vk_err)?;
            if gpu.timestamp_bits > 0 {
                slot.queries = d
                    .create_query_pool(
                        &vk::QueryPoolCreateInfo::default().query_type(vk::QueryType::TIMESTAMP).query_count(2),
                        None,
                    )
                    .map_err(vk_err)?;
            }
        }
        Ok(slot)
    }

    pub fn submit(&mut self, gpu: &mut Gpu, mut frame: Dispatch<'_>) -> Result<Sync> {
        let mut sync = Sync::acquire(gpu, frame.images)?;
        let d = &self.dev;
        let cmd = self.command;
        let [raw, output] = frame.images;
        let buffers = [raw, output, &self.meter, frame.grid];
        let descriptors = buffers.map(|b| vk::DescriptorBufferInfo::default().buffer(b.handle).range(vk::WHOLE_SIZE));
        let writes = [0, 1, 2, 3].map(|i| {
            vk::WriteDescriptorSet::default()
                .dst_set(self.set)
                .dst_binding(i as u32)
                .descriptor_type(STORAGE)
                .buffer_info(&descriptors[i..=i])
        });
        let [src, dst, crop, black, ..] = frame.params;
        let format = if frame.processed { 0 } else { src[3] >> 2 };
        let filter = !frame.processed && frame.noise != [0.; 2];
        if filter {
            // Fit the two noise coefficients into the 128-byte ISP push constants.
            let [r, gr, gb, b] = black;
            frame.params[3] = [r | (gr << 16), gb | (b << 16), frame.noise[0].to_bits(), frame.noise[1].to_bits()];
        }
        let [width, height, stride, code] = dst;
        let [_, _, crop_w, crop_h] = crop;
        let window = frame.meter.and_then(|r| meter_window(crop, r));
        let area = window.unwrap_or(crop);
        let [_, _, w, h] = area;
        let step = if w * h <= 256 * 256 {
            2
        } else if w * h <= 512 * 512 {
            4
        } else {
            8
        };
        let meter = [src, [step, u32::from(window.is_some()), 0, 0], area, black];
        // Bayer as packed RAW10 or in 16-bit words.
        let readable = src[3] < 4 || (src[3] >= 24 && src[3] & 4 == 0 && src[2] % 4 == 0);
        let aligned = readable && src[0] % 4 == 0 && stride % 4 == 0 && (code != 0 || width % 4 == 0);
        let unshaded = frame.params[5][3] == 0;
        let native = (width, height) == (crop_w, crop_h);
        let mode = match frame.demosaic {
            Demosaic::Bilinear if aligned && unshaded && crop_w <= width * 2 && crop_h <= height * 2 => {
                2 + usize::from(!native)
            }
            Demosaic::Malvar if aligned && unshaded && native => 4,
            Demosaic::Bilinear => 0,
            Demosaic::Malvar => 1,
        };
        let (stats, pipeline) = gpu.raw_pipelines(format, mode, filter).map_err(vk_err)?;
        // SAFETY: only idle slots are reused. All referenced handles belong to gpu
        // and remain live through the slot fence. Each descriptor covers a checked
        // buffer. Both push constant slices are fully initialised and padding-free.
        unsafe {
            d.reset_fences(&[self.fence]).map_err(vk_err)?;
            d.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty()).map_err(vk_err)?;
            d.update_descriptor_sets(&writes, &[]);
            d.begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default()).map_err(vk_err)?;
            if gpu.timestamp_bits > 0 {
                d.cmd_reset_query_pool(cmd, self.queries, 0, 2);
                d.cmd_write_timestamp(cmd, Stage::TOP_OF_PIPE, self.queries, 0);
            }
            let transfer = |acquire: bool| {
                let mut barriers = Vec::new();
                for (b, access) in
                    frame.images.into_iter().zip([Access::SHADER_READ, Access::SHADER_READ | Access::SHADER_WRITE])
                {
                    if b.dma.is_none() {
                        continue;
                    }
                    let barrier = vk::BufferMemoryBarrier::default().buffer(b.handle).size(vk::WHOLE_SIZE);
                    barriers.push(if acquire {
                        barrier
                            .src_queue_family_index(gpu.foreign)
                            .dst_queue_family_index(gpu.family)
                            .dst_access_mask(access)
                    } else {
                        barrier
                            .src_queue_family_index(gpu.family)
                            .dst_queue_family_index(gpu.foreign)
                            .src_access_mask(access)
                    });
                }
                if !barriers.is_empty() {
                    d.cmd_pipeline_barrier(
                        cmd,
                        Stage::ALL_COMMANDS,
                        Stage::ALL_COMMANDS,
                        vk::DependencyFlags::empty(),
                        &[],
                        &barriers,
                        &[],
                    );
                }
            };
            transfer(true);
            d.cmd_fill_buffer(cmd, self.meter.handle, 0, vk::WHOLE_SIZE, 0);
            d.cmd_pipeline_barrier(
                cmd,
                Stage::TRANSFER,
                Stage::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[vk::MemoryBarrier::default()
                    .src_access_mask(Access::TRANSFER_WRITE)
                    .dst_access_mask(Access::SHADER_READ | Access::SHADER_WRITE)],
                &[],
                &[],
            );
            let push = |params: &[[u32; 4]]| {
                let data = std::slice::from_raw_parts(params.as_ptr().cast(), size_of_val(params));
                d.cmd_push_constants(cmd, gpu.layout, COMPUTE, 0, data);
            };
            d.cmd_bind_descriptor_sets(cmd, vk::PipelineBindPoint::COMPUTE, gpu.layout, 0, &[self.set], &[]);
            if frame.processed {
                push(&frame.params);
                d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, gpu.convert);
                d.cmd_dispatch(cmd, width.div_ceil(4 * 8), height.div_ceil(2 * 8), 1);
            } else {
                push(&meter);
                d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, stats);
                d.cmd_dispatch(cmd, w.div_ceil(16 * step), h.div_ceil(8 * step), 1);
                push(&frame.params);
                d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, pipeline);
                let shift = frame.params[4][3];
                d.cmd_dispatch(cmd, width.div_ceil(16 >> shift), height.div_ceil(8 >> shift), 1);
            }
            transfer(false);
            d.cmd_pipeline_barrier(
                cmd,
                Stage::COMPUTE_SHADER,
                Stage::HOST,
                vk::DependencyFlags::empty(),
                &[vk::MemoryBarrier::default()
                    .src_access_mask(Access::SHADER_WRITE)
                    .dst_access_mask(Access::HOST_READ)],
                &[],
                &[],
            );
            if gpu.timestamp_bits > 0 {
                d.cmd_write_timestamp(cmd, Stage::BOTTOM_OF_PIPE, self.queries, 1);
            }
            d.end_command_buffer(cmd).map_err(vk_err)?;
            let commands = [cmd];
            let stages = [Stage::ALL_COMMANDS; 2];
            let submit = vk::SubmitInfo::default()
                .command_buffers(&commands)
                .wait_semaphores(&sync.waits)
                .wait_dst_stage_mask(&stages[..sync.waits.len()])
                .signal_semaphores(&sync.signals);
            d.queue_submit(d.get_device_queue(gpu.family, 0), &[submit], self.fence).map_err(vk_err)?;
        }
        // `finish` asks the Vulkan fence. Without a published fence, only `poll_fd` gives no wakeup.
        let _ = sync.publish(gpu, frame.images, self.fence);
        Ok(sync)
    }

    pub fn done(&self) -> Result<bool> {
        // SAFETY: only queried for a live slot with a submitted fence.
        unsafe { self.dev.get_fence_status(self.fence) }.map_err(vk_err)
    }

    pub fn result(&self, gpu: &Gpu, sequence: u32) -> Result<(FrameStats, Option<f64>)> {
        let mut counters = [0; COUNTERS];
        self.meter.read(&mut counters)?;
        let [r, g, b, count, edges, level] = <[u32; 6]>::try_from(&counters[256..]).unwrap();
        let stats = FrameStats {
            sequence,
            luma_histogram: counters[..256].to_vec(),
            mean_rgb: [r, g, b].map(|sum| sum as f32 / (count.max(1) as f32 * 1023.)),
            sharpness: edges as f32 / level.max(1) as f32,
            cells: Default::default(),
        };
        let ms = if gpu.timestamp_bits == 0 {
            None
        } else {
            let mut times = [0u64; 2];
            // SAFETY: the fence covers both timestamps, each backed by a u64.
            unsafe { self.dev.get_query_pool_results(self.queries, 0, &mut times, vk::QueryResultFlags::TYPE_64) }
                .map_err(vk_err)?;
            let ticks = times[1].wrapping_sub(times[0]) & (u64::MAX >> (64 - gpu.timestamp_bits));
            Some(ticks as f64 * f64::from(gpu.period) / 1e6)
        };
        Ok((stats, ms))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        // SAFETY: the owner drains work and joins any fence waiter first.
        unsafe {
            self.dev.destroy_query_pool(self.queries, None);
            self.dev.destroy_fence(self.fence, None);
        }
    }
}
