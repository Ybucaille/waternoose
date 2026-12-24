//! What the wrapped `Set*`/`Create*` calls record: guest object to shader/declaration maps and the
//! currently bound resources, all by guest object address (no Vulkan here). The native consumers of
//! batches 3-4 (draws, `Clear`, `Resolve`) read it together with the device structure.

use crate::decode::VertexElement;
use std::collections::HashMap;

/// One vertex stream binding (`SetStreamSource`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stream {
    pub vb: u32,
    pub offset: u32,
    pub stride: u32,
}

#[derive(Default)]
pub struct State {
    /// Shader object (`CreateVertexShader`/`CreatePixelShader` result) to its container's guest address.
    shader_container: HashMap<u32, u32>,
    runtime_container: HashMap<u32, u32>,
    /// Frame at which each runtime shader object was last read back (see `set_runtime_container`).
    runtime_frame: HashMap<u32, u64>,
    /// Declaration object to its elements, copied at creation.
    decls: HashMap<u32, Vec<VertexElement>>,
    pub streams: [Stream; 16],
    pub indices: u32,
    pub decl: u32,
    pub vs: u32,
    pub ps: u32,
    /// Texture object per sampler slot.
    pub textures: [u32; 16],
    pub render_targets: [u32; 4],
    pub depth: u32,
    /// Texture bindings of the command buffer being replayed: they replace `textures` (the main device's) while set.
    pub tex_override: Option<[u32; 16]>,
    /// The device snapshot of the draw being run, when its constant blocks are to be read from it.
    pub snapshot: Option<std::sync::Arc<Vec<u8>>>,
}

impl State {
    pub fn create_shader(&mut self, obj: u32, container: u32) {
        if obj != 0 {
            self.shader_container.insert(obj, container);
        }
    }
    pub fn create_decl(&mut self, obj: u32, elements: Vec<VertexElement>) {
        if obj != 0 {
            self.decls.insert(obj, elements);
        }
    }
    /// Container address of a shader object (`0` when unknown or unbound).
    pub fn container_of(&self, obj: u32) -> u32 {
        self.shader_container.get(&obj).or_else(|| self.runtime_container.get(&obj)).copied().unwrap_or(0)
    }
    /// True when a `CreateXShader` hook recorded the object (its container is then trusted as is).
    pub fn hooked_shader(&self, obj: u32) -> bool {
        self.shader_container.contains_key(&obj)
    }
    /// Container found by looking at the object when it is bound (re-resolved at every bind: the object's memory
    /// may be reused by another shader).
    pub fn set_runtime_container(&mut self, obj: u32, container: u32, frame: u64) {
        self.runtime_container.insert(obj, container);
        self.runtime_frame.insert(obj, frame);
    }
    /// True when the object was already read back during `frame`: reading its microcode and hashing it costs
    /// tens of microseconds and a draw binds two objects, so an object is re-read once per frame only.
    pub fn runtime_fresh(&self, obj: u32, frame: u64) -> bool {
        self.runtime_frame.get(&obj) == Some(&frame)
    }
    pub fn vs_container(&self) -> u32 {
        self.container_of(self.vs)
    }
    pub fn ps_container(&self) -> u32 {
        self.container_of(self.ps)
    }
    pub fn elements(&self, decl: u32) -> Option<&[VertexElement]> {
        self.decls.get(&decl).map(Vec::as_slice)
    }
    pub fn set_stream(&mut self, stream: u32, vb: u32, offset: u32, stride: u32) {
        if let Some(s) = self.streams.get_mut(stream as usize) {
            *s = Stream { vb, offset, stride };
        }
    }
    /// The texture object bound to a sampler slot (the replayed command buffer's, if one is being replayed).
    pub fn texture(&self, slot: u32) -> u32 {
        self.tex_override.as_ref().unwrap_or(&self.textures).get(slot as usize).copied().unwrap_or(0)
    }
    pub fn set_texture(&mut self, slot: u32, tex: u32) {
        if let Some(s) = self.textures.get_mut(slot as usize) {
            *s = tex;
        }
    }
    pub fn set_render_target(&mut self, index: u32, surface: u32) {
        if let Some(s) = self.render_targets.get_mut(index as usize) {
            *s = surface;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bindings() {
        let mut s = State::default();
        s.create_shader(0x1032_ECC0, 0x9800_2338);
        s.create_shader(0x1032_F0D0, 0x9800_2418);
        s.vs = 0x1032_ECC0;
        s.ps = 0x1032_F0D0;
        assert_eq!((s.vs_container(), s.ps_container()), (0x9800_2338, 0x9800_2418));
        s.ps = 0x1234;
        assert_eq!(s.ps_container(), 0);
        s.set_stream(0, 0x1040_FAC0, 0, 32);
        s.set_stream(99, 1, 2, 3); // out of range: ignored
        assert_eq!(s.streams[0], Stream { vb: 0x1040_FAC0, offset: 0, stride: 32 });
        s.set_texture(3, 0x1032_F2C0);
        s.set_render_target(0, 0x103E_6FD0);
        assert_eq!((s.textures[3], s.render_targets[0]), (0x1032_F2C0, 0x103E_6FD0));
        assert_eq!(s.texture(3), 0x1032_F2C0);
        let mut o = [0u32; 16];
        o[3] = 0x77;
        s.tex_override = Some(o);
        assert_eq!((s.texture(3), s.texture(4), s.texture(99)), (0x77, 0, 0));
        s.tex_override = None;
        assert_eq!(s.texture(3), 0x1032_F2C0);
        s.create_decl(0x1032_C780, vec![VertexElement::decode(0, 0x002A_23B9, 0)]);
        assert_eq!(s.elements(0x1032_C780).unwrap().len(), 1);
        assert!(s.elements(0).is_none());
    }
}
