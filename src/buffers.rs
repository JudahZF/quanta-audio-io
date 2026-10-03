use crate::{AudioBlock, Callback, HostTimestamp, MAX_BUFFER_FRAMES};

/// Callback-owned planar storage. It is allocated only when the stream opens.
pub(crate) struct Buffers {
    pub(crate) inputs: Vec<Vec<f32>>,
    pub(crate) outputs: Vec<Vec<f32>>,
}

impl Buffers {
    pub(crate) fn new(input_channels: u16, output_channels: u16) -> Self {
        let channels = |count| {
            (0..count)
                .map(|_| vec![0.0; MAX_BUFFER_FRAMES as usize])
                .collect()
        };
        Self {
            inputs: channels(input_channels),
            outputs: channels(output_channels),
        }
    }

    pub(crate) fn process(
        &mut self,
        callback: &mut dyn Callback,
        frames: usize,
        sample_time: u64,
        host_timestamp: HostTimestamp,
    ) {
        debug_assert!(frames > 0 && frames <= MAX_BUFFER_FRAMES as usize);
        for output in &mut self.outputs {
            output[..frames].fill(0.0);
        }
        callback.process(AudioBlock {
            inputs: &self.inputs,
            outputs: &mut self.outputs,
            frames,
            sample_time,
            host_timestamp,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FullWidthCheck;
    impl Callback for FullWidthCheck {
        fn process(&mut self, mut block: AudioBlock<'_>) {
            for channel in 0..block.output_channels() {
                let first = block.input(channel).unwrap()[0];
                block.output(channel).unwrap().fill(first);
            }
        }
    }

    #[test]
    fn full_width_planar_callback_neither_allocates_nor_frees() {
        let mut buffers = Buffers::new(crate::MAX_CHANNELS, crate::MAX_CHANNELS);
        let mut callback = FullWidthCheck;
        assert_no_alloc::assert_no_alloc(|| {
            buffers.process(
                &mut callback,
                MAX_BUFFER_FRAMES as usize,
                0,
                HostTimestamp { nanoseconds: 0 },
            );
            buffers.process(
                &mut callback,
                1,
                u64::from(MAX_BUFFER_FRAMES),
                HostTimestamp { nanoseconds: 1 },
            );
        });
    }

    struct PlanarCheck;
    impl Callback for PlanarCheck {
        fn process(&mut self, mut block: AudioBlock<'_>) {
            assert_eq!(block.frames(), 3);
            assert_eq!(block.input_channels(), 2);
            assert_eq!(block.output_channels(), 2);
            assert_eq!(block.input(0), Some(&[1.0, 2.0, 3.0][..]));
            assert_eq!(block.input(1), Some(&[4.0, 5.0, 6.0][..]));
            assert_eq!(block.input(2), None);
            assert_eq!(block.output(2), None);
            assert_eq!(block.sample_time(), 17);
            assert_eq!(block.host_timestamp().nanoseconds, 42);
            assert_eq!(block.output(0).unwrap(), &[0.0; 3]);
            assert_eq!(block.output(1).unwrap(), &[0.0; 3]);
            block.output(0).unwrap().copy_from_slice(&[7.0, 8.0, 9.0]);
        }
    }

    #[test]
    fn channel_views_are_planar_bounded_and_outputs_start_silent() {
        let mut buffers = Buffers::new(2, 2);
        buffers.inputs[0][..3].copy_from_slice(&[1.0, 2.0, 3.0]);
        buffers.inputs[1][..3].copy_from_slice(&[4.0, 5.0, 6.0]);
        buffers.outputs[0].fill(99.0);
        buffers.outputs[1].fill(99.0);
        buffers.process(&mut PlanarCheck, 3, 17, HostTimestamp { nanoseconds: 42 });
        assert_eq!(&buffers.outputs[0][..3], &[7.0, 8.0, 9.0]);
        assert_eq!(&buffers.outputs[1][..3], &[0.0; 3]);
        assert_eq!(buffers.outputs[0][3].to_bits(), 99.0_f32.to_bits());
        buffers.process(&mut PlanarCheck, 3, 17, HostTimestamp { nanoseconds: 42 });
    }
}
