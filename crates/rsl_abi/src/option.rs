//! ABI-stable `Option` and `Result` mirrors.
//!
//! Both use `#[repr(C, u8)]` so the discriminant is a single byte at offset
//! zero, followed by the payload at the natural alignment of the largest
//! variant. This is the layout rslc's prelude `Option<T>` / `Result<T, E>`
//! agree on with the dylib.

#[repr(C, u8)]
#[derive(Debug)]
pub enum SOption<T> {
    None,
    Some(T),
}

impl<T> SOption<T> {
    pub fn from_option(o: Option<T>) -> Self {
        match o {
            Some(v) => Self::Some(v),
            None => Self::None,
        }
    }

    pub fn into_option(self) -> Option<T> {
        match self {
            Self::Some(v) => Some(v),
            Self::None => None,
        }
    }
}

impl<T> From<Option<T>> for SOption<T> {
    fn from(o: Option<T>) -> Self {
        Self::from_option(o)
    }
}

#[repr(C, u8)]
#[derive(Debug)]
pub enum SResult<T, E> {
    Ok(T),
    Err(E),
}

impl<T, E> SResult<T, E> {
    pub fn from_result(r: Result<T, E>) -> Self {
        match r {
            Ok(v) => Self::Ok(v),
            Err(e) => Self::Err(e),
        }
    }

    pub fn into_result(self) -> Result<T, E> {
        match self {
            Self::Ok(v) => Ok(v),
            Self::Err(e) => Err(e),
        }
    }
}

impl<T, E> From<Result<T, E>> for SResult<T, E> {
    fn from(r: Result<T, E>) -> Self {
        Self::from_result(r)
    }
}
