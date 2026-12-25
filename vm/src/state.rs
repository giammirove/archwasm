//! Saving and restoring the machine, except for RAM, which the host copies page by page.
//!
//! The same code walks the fields in both directions, so the two cannot disagree.

use std::collections::VecDeque;

/// Change this whenever the saved fields change; states of another version are refused.
const VERSION: u32 = 1;

pub struct Stream {
    buf: Vec<u8>,
    at: usize,
    loading: bool,
    /// The input ended early or made no sense.
    pub bad: bool,
}

impl Stream {
    pub fn save() -> Self {
        let mut s = Stream { buf: vec![], at: 0, loading: false, bad: false };
        VERSION.clone().io(&mut s);
        s
    }
    pub fn load(buf: Vec<u8>) -> Self {
        let mut s = Stream { buf, at: 0, loading: true, bad: false };
        let mut v = 0u32;
        v.io(&mut s);
        s.bad |= v != VERSION;
        s
    }
    pub fn finish(self) -> Vec<u8> {
        self.buf
    }
    /// Whether loading consumed everything and found it well-formed.
    pub fn complete(&self) -> bool {
        !self.bad && self.at == self.buf.len()
    }
    pub fn loading(&self) -> bool {
        self.loading
    }
    fn bytes(&mut self, b: &mut [u8]) {
        if !self.loading {
            self.buf.extend_from_slice(b);
        } else if let Some(s) = self.buf.get(self.at..self.at + b.len()) {
            b.copy_from_slice(s);
            self.at += b.len();
        } else {
            self.bad = true;
        }
    }
}

pub trait Field {
    fn io(&mut self, s: &mut Stream);
}

macro_rules! numbers {
    ($($t:ty)*) => { $(impl Field for $t {
        fn io(&mut self, s: &mut Stream) {
            let mut b = self.to_le_bytes();
            s.bytes(&mut b);
            *self = <$t>::from_le_bytes(b);
        }
    })* };
}
numbers! { u8 u16 u32 u64 u128 }

impl Field for bool {
    fn io(&mut self, s: &mut Stream) {
        let mut b = *self as u8;
        b.io(s);
        *self = b != 0;
    }
}
impl Field for usize {
    fn io(&mut self, s: &mut Stream) {
        let mut v = *self as u64;
        v.io(s);
        *self = v as usize;
    }
}
impl<T: Field, const N: usize> Field for [T; N] {
    fn io(&mut self, s: &mut Stream) {
        self.iter_mut().for_each(|v| v.io(s));
    }
}
impl<A: Field, B: Field> Field for (A, B) {
    fn io(&mut self, s: &mut Stream) {
        self.0.io(s);
        self.1.io(s);
    }
}
impl<T: Field + Default> Field for Option<T> {
    fn io(&mut self, s: &mut Stream) {
        let mut some = self.is_some();
        some.io(s);
        if s.loading {
            *self = some.then(T::default);
        }
        if let Some(v) = self {
            v.io(s);
        }
    }
}
impl<T: Field + Default + Clone> Field for Vec<T> {
    fn io(&mut self, s: &mut Stream) {
        let mut n = self.len();
        n.io(s);
        if s.loading {
            if n > s.buf.len() {
                s.bad = true;
                return;
            }
            self.clear();
            self.resize(n, T::default());
        }
        self.iter_mut().for_each(|v| v.io(s));
    }
}
impl Field for VecDeque<u8> {
    fn io(&mut self, s: &mut Stream) {
        let mut v: Vec<u8> = self.iter().copied().collect();
        v.io(s);
        *self = v.into();
    }
}

/// Implement `Field` for a struct by listing its fields.
#[macro_export]
macro_rules! fields {
    ($t:ty: $($f:ident)*) => {
        impl $crate::state::Field for $t {
            fn io(&mut self, s: &mut $crate::state::Stream) {
                $($crate::state::Field::io(&mut self.$f, s);)*
            }
        }
    };
}
