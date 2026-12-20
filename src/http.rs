//! HTTP through WinHTTP, which brings Windows' own TLS, certificates and proxy settings.

use std::ffi::c_void;
use std::io::{Error, Read, Result};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, GetLastError};
use windows_sys::Win32::Networking::WinHttp::*;

use crate::win::wide;

struct Handle(*mut c_void);

// WinHTTP handles may be used from any thread; a request is used by one at a time.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Handle {
    fn new(handle: *mut c_void) -> Result<Handle> {
        if handle.is_null() { Err(last_error()) } else { Ok(Handle(handle)) }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { WinHttpCloseHandle(self.0) };
    }
}

fn last_error() -> Error {
    let code = unsafe { GetLastError() };
    Error::other(match code {
        12002 => "the connection timed out".into(),
        12007 => "the address was not found".into(),
        12029 => "no connection".into(),
        12030 | 12152 => "the connection was lost".into(),
        12175 => "no secure connection".into(),
        _ => format!("network error {code}"),
    })
}

fn done(result: i32) -> Result<()> {
    if result == 0 { Err(last_error()) } else { Ok(()) }
}

pub enum Body<'a> {
    Empty,
    Bytes(&'a [u8]),
    /// This many bytes, which the function gives piece by piece.
    Stream(u64, &'a mut dyn FnMut(&mut [u8]) -> Result<()>),
}

#[derive(Clone, Copy, PartialEq)]
pub enum Answer {
    /// Text, which may come compressed.
    Text,
    /// Bytes as they are, so that their number is known.
    Raw,
    /// As `Raw`, and from wherever the server redirects to, but never from HTTPS to HTTP.
    RawFollowed,
}

pub struct Http(Handle);

impl Http {
    pub fn new() -> Result<Http> {
        let agent = wide(concat!("GDrive2Drive/", env!("CARGO_PKG_VERSION")));
        let access = WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY;
        let session = unsafe { WinHttpOpen(agent.as_ptr(), access, null(), null(), 0) };
        let session = Handle::new(session)?;
        done(unsafe { WinHttpSetTimeouts(session.0, 15_000, 15_000, 30_000, 60_000) })?;
        Ok(Http(session))
    }

    /// Sends a request and waits for the head of the answer. `headers` are whole lines.
    pub fn send(
        &self,
        method: &str,
        url: &str,
        headers: &[String],
        mut body: Body,
        answer: Answer,
    ) -> Result<Response> {
        let bad = || Error::other("the address is not valid");
        let (scheme, rest) = url.split_once("://").ok_or_else(bad)?;
        let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let secure = scheme == "https";
        let (host, port) = match host.split_once(':') {
            Some((host, port)) => (host, port.parse().map_err(|_| bad())?),
            None => (host, if secure { 443 } else { 80 }),
        };
        let (method, host, path) = (wide(method), wide(host), wide(path));
        let connection = Handle::new(unsafe { WinHttpConnect(self.0.0, host.as_ptr(), port, 0) })?;
        let flags = if secure { WINHTTP_FLAG_SECURE } else { 0 };
        let request = Handle::new(unsafe {
            let (method, path) = (method.as_ptr(), path.as_ptr());
            WinHttpOpenRequest(connection.0, method, path, null(), null(), null(), flags)
        })?;
        let set = |option, value: u32| {
            let value = &raw const value as *const c_void;
            done(unsafe { WinHttpSetOption(request.0, option, value, 4) })
        };
        if answer != Answer::RawFollowed {
            // Google answers an unfinished upload with a status that otherwise is a redirect.
            set(WINHTTP_OPTION_DISABLE_FEATURE, WINHTTP_DISABLE_REDIRECTS)?;
        }
        if answer == Answer::Text {
            set(WINHTTP_OPTION_DECOMPRESSION, WINHTTP_DECOMPRESSION_FLAG_GZIP)?;
        }
        let mut lines: String = headers.iter().map(|line| format!("{line}\r\n")).collect();
        if let Body::Stream(length, _) = &body {
            // As a header, since the parameter for it ends at 4 GB.
            lines += &format!("Content-Length: {length}\r\n");
        }
        let lines = wide(&lines);
        let (data, length) = match &body {
            Body::Bytes(bytes) => (bytes.as_ptr() as *const c_void, bytes.len() as u32),
            _ => (null(), 0),
        };
        done(unsafe {
            let count = lines.len() as u32 - 1;
            let lines = if count == 0 { null() } else { lines.as_ptr() };
            WinHttpSendRequest(request.0, lines, count, data, length, length, 0)
        })?;
        let mut lost = None;
        if let Body::Stream(length, give) = &mut body {
            let (mut left, mut buffer) = (*length, vec![0; 128 << 10]);
            while left > 0 && lost.is_none() {
                let mut piece = &mut buffer[..left.min(128 << 10) as usize];
                give(piece)?;
                while !piece.is_empty() {
                    let (data, length) = (piece.as_ptr() as *const c_void, piece.len() as u32);
                    let mut written = 0;
                    if let Err(e) =
                        done(unsafe { WinHttpWriteData(request.0, data, length, &mut written) })
                    {
                        // The server may have refused before it had everything, and says why.
                        lost = Some(e);
                        break;
                    }
                    left -= u64::from(written);
                    piece = &mut piece[written as usize..];
                }
            }
        }
        match (done(unsafe { WinHttpReceiveResponse(request.0, null_mut()) }), lost) {
            (Err(_), Some(lost)) => return Err(lost),
            (received, _) => received?,
        }
        let (mut status, mut size) = (0u32, 4u32);
        done(unsafe {
            let what = WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER;
            let out = &raw mut status as *mut c_void;
            WinHttpQueryHeaders(request.0, what, null(), out, &mut size, null_mut())
        })?;
        Ok(Response { status, request, _connection: connection })
    }
}

/// An answer whose body is yet to be read.
pub struct Response {
    pub status: u32,
    request: Handle,
    _connection: Handle,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<String> {
        let name = wide(name);
        let (mut text, mut size) = (vec![0u16; 1024], 2048);
        loop {
            let found = unsafe {
                let (what, out) = (WINHTTP_QUERY_CUSTOM, text.as_mut_ptr() as *mut c_void);
                let request = self.request.0;
                WinHttpQueryHeaders(request, what, name.as_ptr(), out, &mut size, null_mut())
            };
            if found != 0 {
                return Some(String::from_utf16_lossy(&text[..size as usize / 2]));
            }
            if unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER {
                return None;
            }
            text = vec![0; size as usize / 2 + 1];
        }
    }

    /// The whole body, if it is not larger than `limit`.
    pub fn whole(&mut self, limit: u64) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.take(limit + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > limit {
            return Err(Error::other("the answer is too long"));
        }
        Ok(bytes)
    }
}

impl Read for Response {
    fn read(&mut self, buffer: &mut [u8]) -> Result<usize> {
        let mut read = 0;
        let (out, length) = (buffer.as_mut_ptr() as *mut c_void, buffer.len() as u32);
        done(unsafe { WinHttpReadData(self.request.0, out, length, &mut read) })?;
        Ok(read as usize)
    }
}
