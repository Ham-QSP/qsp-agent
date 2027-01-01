/*
This program is free software: you can redistribute it and/or modify
it under the terms of the GNU General Public License as published by
the Free Software Foundation, either version 3 of the License,
or (at your option) any later version.

This program is distributed in the hope that it will be useful, but
WITHOUT ANY WARRANTY; without even the implied warranty of
MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU
General Public License for more details.

You should have received a copy of the GNU General Public License
along with this program. If not, see <https://www.gnu.org/licenses/>
 */
use std::borrow::Cow;
use std::ffi::{c_int, CStr};
use std::sync::{Mutex, PoisonError};

#[derive(Debug)]
pub struct HamLibError<'a> {
    pub error_code: u32,
    pub message: Cow<'a, str>,
}

impl<'a> HamLibError<'a> {
    /// With the description of the error only: `rigerror` adds the last debug messages of hamlib to it.
    pub(crate) fn from_hamlib_error_code(error_code: u32) -> HamLibError<'a> {
        // Hamlib writes every description in the same buffer
        static DESCRIPTION: Mutex<()> = Mutex::new(());
        let _description = DESCRIPTION.lock().unwrap_or_else(PoisonError::into_inner);
        let description = unsafe {
            CStr::from_ptr(crate::hamlib_raw::rigerror2(error_code as c_int)).to_string_lossy()
        };
        HamLibError {
            error_code,
            message: Cow::Owned(description.trim().to_string()),
        }
    }
}
