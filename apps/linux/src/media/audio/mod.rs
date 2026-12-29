//! Audio is shared (`farwing-audio`): processing, the microphone and the
//! playback. What Windows adds to an output is here.
pub(crate) use farwing_audio::{BLOCK, encoder};
// Which of these a build uses depends on its roles.
#[allow(unused_imports)]
pub(crate) use farwing_audio::{dsp, mix, sender};
#[cfg(feature = "publish")]
pub(crate) use farwing_audio::echo;
#[cfg(feature = "controller")]
pub(crate) use farwing_audio::waveform;

#[cfg(feature = "controller")]
pub(crate) use farwing_audio::playback::*;

#[cfg(all(feature = "controller", feature = "publish"))]
pub(crate) use crate::platform::mixer::set_mixer;

/// An output of this program has its session in the volume mixer, and a
/// call's sound goes to the ring this computer's captures take it out with.
#[cfg(feature = "controller")]
pub(crate) fn use_platform_output() {
    set_output_hooks(WindowsOutput);
    #[cfg(feature = "publish")]
    farwing_audio::voice::set_device_hooks(crate::features::voice::capture::WindowsDevices);
}

#[cfg(feature = "controller")]
struct WindowsOutput;

#[cfg(feature = "controller")]
impl OutputHooks for WindowsOutput {
    fn worker_started(&self) {
        crate::platform::mixer::initialize();
    }

    fn call_sound(&self) -> Option<&'static dyn CallSound> {
        crate::platform::call_sound::writer().map(|writer| writer as &dyn CallSound)
    }

    fn mixer(&self, id: &str) -> Option<Box<dyn MixerSession>> {
        crate::platform::mixer::Mixer::open(id).map(|mixer| Box::new(mixer) as Box<dyn MixerSession>)
    }
}

// Each method names the ring's own one, so that a missing one fails to
// compile here instead of calling itself.
#[cfg(feature = "controller")]
impl CallSound for crate::platform::call_sound::Writer {
    fn begin(&self, endpoint: &str) {
        crate::platform::call_sound::Writer::begin(self, endpoint)
    }
    fn end(&self) {
        crate::platform::call_sound::Writer::end(self)
    }
    fn anchor(&self, time: u64, unconsumed: u64) {
        crate::platform::call_sound::Writer::anchor(self, time, unconsumed)
    }
    fn push(&self, block: &[f32; BLOCK * 2], gain: f32) {
        crate::platform::call_sound::Writer::push(self, block, gain)
    }
}

#[cfg(feature = "controller")]
impl MixerSession for crate::platform::mixer::Mixer {
    fn muted(&mut self, call: bool) -> bool {
        crate::platform::mixer::Mixer::muted(self, call)
    }
}
