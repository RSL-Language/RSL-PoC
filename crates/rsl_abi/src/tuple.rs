//! ABI-stable tuples up to arity 12.
//!
//! Rust's native tuples are `repr(Rust)` and not layout-stable across
//! compiler versions. These C-repr structs are the on-the-wire form rsl uses.

macro_rules! impl_stuple {
    ($name:ident, $($field:ident : $ty:ident),+) => {
        #[repr(C)]
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct $name<$($ty),+> { $(pub $field: $ty),+ }

        impl<$($ty),+> $name<$($ty),+> {
            pub fn new($($field: $ty),+) -> Self {
                Self { $($field),+ }
            }

            pub fn into_tuple(self) -> ($($ty,)+) {
                ($(self.$field,)+)
            }
        }

        impl<$($ty),+> From<($($ty,)+)> for $name<$($ty),+> {
            fn from(t: ($($ty,)+)) -> Self {
                #[allow(non_snake_case)]
                let ($($ty,)+) = t;
                Self { $($field: $ty),+ }
            }
        }
    };
}

impl_stuple!(STuple2,  f0: A, f1: B);
impl_stuple!(STuple3,  f0: A, f1: B, f2: C);
impl_stuple!(STuple4,  f0: A, f1: B, f2: C, f3: D);
impl_stuple!(STuple5,  f0: A, f1: B, f2: C, f3: D, f4: E);
impl_stuple!(STuple6,  f0: A, f1: B, f2: C, f3: D, f4: E, f5: F);
impl_stuple!(STuple7,  f0: A, f1: B, f2: C, f3: D, f4: E, f5: F, f6: G);
impl_stuple!(STuple8,  f0: A, f1: B, f2: C, f3: D, f4: E, f5: F, f6: G, f7: H);
impl_stuple!(STuple9,  f0: A, f1: B, f2: C, f3: D, f4: E, f5: F, f6: G, f7: H, f8: I);
impl_stuple!(STuple10, f0: A, f1: B, f2: C, f3: D, f4: E, f5: F, f6: G, f7: H, f8: I, f9: J);
impl_stuple!(STuple11, f0: A, f1: B, f2: C, f3: D, f4: E, f5: F, f6: G, f7: H, f8: I, f9: J, f10: K);
impl_stuple!(STuple12, f0: A, f1: B, f2: C, f3: D, f4: E, f5: F, f6: G, f7: H, f8: I, f9: J, f10: K, f11: L);
