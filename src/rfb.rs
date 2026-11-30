// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
// Copyright 2022 Oxide Computer Company

use bitflags::bitflags;
use futures::future::BoxFuture;
use futures::FutureExt;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::encodings::{Encoding, EncodingType};
use crate::keysym::KeySym;
use crate::pixel_formats::rgb_888;

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("invalid protocol version message")]
    InvalidProtocolVersion,

    #[error("invalid security type message ({0})")]
    InvalidSecurityType(u8),

    #[error("invalid text encoding")]
    InvalidTextEncoding,

    #[error("unknown client message type ({0})")]
    UnknownClientMessageType(u8),

    #[error("unknown server message type ({0})")]
    UnknownServerMessageType(u8),

    #[error(transparent)]
    KeySymError(#[from] crate::keysym::KeySymError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("unsupported framebuffer encoding ({0})")]
    UnsupportedEncoding(i32),

    #[error("decompression error: {0}")]
    Decompress(String),

    #[error("the server declared a {what} of {len} bytes, over the {max} byte limit")]
    TooLarge {
        what: &'static str,
        len: u64,
        max: u64,
    },

    #[error("the server uses a colour map, which this client does not support")]
    ColorMapUnsupported,
}

/// The largest pixel payload one rectangle may declare: 64 MiB, a 4096x4096
/// desktop at 4 bytes a pixel. Every length below comes from the peer and
/// sizes an allocation, so each is checked before the buffer is made.
pub const MAX_RECT_BYTES: usize = 64 * 1024 * 1024;

/// The longest text the peer may send: a desktop name, a refusal reason, a
/// clipboard.
pub const MAX_TEXT_BYTES: usize = 1024 * 1024;

/// A zeroed buffer of the `len` the peer declared, or `TooLarge`.
pub fn bounded_buf(what: &'static str, len: u64, max: usize) -> Result<Vec<u8>, ProtocolError> {
    if len > max as u64 {
        return Err(ProtocolError::TooLarge {
            what,
            len,
            max: max as u64,
        });
    }
    Ok(vec![0u8; len as usize])
}

pub trait ReadMessage {
    fn read_from<'a, R>(stream: &'a mut R) -> BoxFuture<'a, Result<Self, ProtocolError>>
    where
        R: AsyncRead + Unpin + Send,
        Self: Sized;
}

pub trait WriteMessage {
    fn write_to<'a, W>(self, stream: &'a mut W) -> BoxFuture<'a, Result<(), ProtocolError>>
    where
        W: AsyncWrite + Unpin + Send;
}

#[derive(Debug, Copy, Clone, PartialEq, PartialOrd)]
pub enum ProtoVersion {
    Rfb33,
    Rfb37,
    Rfb38,
}

impl ReadMessage for ProtoVersion {
    fn read_from<'a, R>(stream: &'a mut R) -> BoxFuture<'a, Result<Self, ProtocolError>>
    where
        R: AsyncRead + Unpin + Send,
    {
        async move {
            let mut buf = [0u8; 12];
            stream.read_exact(&mut buf).await?;

            match &buf {
                b"RFB 003.003\n" => Ok(ProtoVersion::Rfb33),
                b"RFB 003.007\n" => Ok(ProtoVersion::Rfb37),
                b"RFB 003.008\n" => Ok(ProtoVersion::Rfb38),
                _ => Err(ProtocolError::InvalidProtocolVersion),
            }
        }
        .boxed()
    }
}

impl WriteMessage for ProtoVersion {
    fn write_to<'a, W>(self, stream: &'a mut W) -> BoxFuture<'a, Result<(), ProtocolError>>
    where
        W: AsyncWrite + Unpin + Send,
    {
        async move {
            let s = match self {
                ProtoVersion::Rfb33 => b"RFB 003.003\n",
                ProtoVersion::Rfb37 => b"RFB 003.007\n",
                ProtoVersion::Rfb38 => b"RFB 003.008\n",
            };

            Ok(stream.write_all(s).await?)
        }
        .boxed()
    }
}

// Section 7.1.2
#[derive(Debug, Clone)]
pub struct SecurityTypes(pub Vec<SecurityType>);

#[derive(Clone, PartialEq, Debug)]
pub enum SecurityType {
    None,
    VncAuthentication,
}

impl ReadMessage for SecurityTypes {
    fn read_from<'a, R>(stream: &'a mut R) -> BoxFuture<'a, Result<Self, ProtocolError>>
    where
        R: AsyncRead + Unpin + Send,
    {
        async {
            let n = stream.read_u8().await?;
            let mut types = Vec::with_capacity(n as usize);
            for _ in 0..n {
                let t = SecurityType::read_from(stream).await?;
                types.push(t);
            }

            Ok(SecurityTypes(types))
        }
        .boxed()
    }
}

impl WriteMessage for SecurityTypes {
    fn write_to<'a, W>(self, stream: &'a mut W) -> BoxFuture<'a, Result<(), ProtocolError>>
    where
        W: AsyncWrite + Unpin + Send,
    {
        async move {
            // TODO: fix cast
            stream.write_u8(self.0.len() as u8).await?;
            for t in self.0.into_iter() {
                t.write_to(stream).await?;
            }

            Ok(())
        }
        .boxed()
    }
}

impl ReadMessage for SecurityType {
    fn read_from<'a, R>(stream: &'a mut R) -> BoxFuture<'a, Result<Self, ProtocolError>>
    where
        R: AsyncRead + Unpin + Send,
    {
        async move {
            let t = stream.read_u8().await?;
            match t {
                1 => Ok(SecurityType::None),
                2 => Ok(SecurityType::VncAuthentication),
                v => Err(ProtocolError::InvalidSecurityType(v)),
            }
        }
        .boxed()
    }
}

impl WriteMessage for SecurityType {
    fn write_to<'a, W>(self, stream: &'a mut W) -> BoxFuture<'a, Result<(), ProtocolError>>
    where
        W: AsyncWrite + Unpin + Send,
    {
        async move {
            let val = match self {
                SecurityType::None => 1,
                SecurityType::VncAuthentication => 2,
            };
            stream.write_u8(val).await?;

            Ok(())
        }
        .boxed()
    }
}

// Section 7.1.3
#[derive(Debug)]
pub enum SecurityResult {
    Success,
    Failure(String),
}

impl ReadMessage for SecurityResult {
    fn read_from<'a, R>(stream: &'a mut R) -> BoxFuture<'a, Result<Self, ProtocolError>>
    where
        R: AsyncRead + Unpin + Send,
    {
        async {
            let flag = stream.read_u32().await?;
            match flag {
                0 => Ok(SecurityResult::Success),
                _ => {
                    let len = stream.read_u32().await?;
                    let mut buf = bounded_buf("refusal reason", len.into(), MAX_TEXT_BYTES)?;
                    stream.read_exact(&mut buf).await?;
                    let s = String::from_utf8(buf).map_err(|_| ProtocolError::InvalidTextEncoding)?;
                    Ok(SecurityResult::Failure(s))
                }
            }
        }
        .boxed()
    }
}

impl WriteMessage for SecurityResult {
    fn write_to<'a, W>(self, stream: &'a mut W) -> BoxFuture<'a, Result<(), ProtocolError>>
    where
        W: AsyncWrite + Unpin + Send,
    {
        async move {
            match self {
                SecurityResult::Success => {
                    stream.write_u32(0).await?;
                }
                SecurityResult::Failure(s) => {
                    stream.write_u32(1).await?;
                    stream.write_all(s.as_bytes()).await?;
                }
            };

            Ok(())
        }
        .boxed()
    }
}

// Section 7.3.1
#[derive(Debug, Clone)]
pub struct ClientInit {
    pub shared: bool,
}

impl ReadMessage for ClientInit {
    fn read_from<'a, R>(stream: &'a mut R) -> BoxFuture<'a, Result<Self, ProtocolError>>
    where
        R: AsyncRead + Unpin + Send,
    {
        async {
            let flag = stream.read_u8().await?;
            match flag {
                0 => Ok(ClientInit { shared: false }),
                _ => Ok(ClientInit { shared: true }),
            }
        }
        .boxed()
    }
}

impl WriteMessage for ClientInit {
    fn write_to<'a, W>(self, stream: &'a mut W) -> BoxFuture<'a, Result<(), ProtocolError>>
    where
        W: AsyncWrite + Unpin + Send,
    {
        async move {
            stream.write_u8(self.shared as u8).await?;
            Ok(())
        }
        .boxed()
    }
}


// Section 7.3.2
#[derive(Debug, Clone)]
pub struct ServerInit {
    pub initial_res: Resolution,
    pub pixel_format: PixelFormat,
    pub name: String,
}

impl ServerInit {
    pub fn new(width: u16, height: u16, name: String, pixel_format: PixelFormat) -> Self {
        Self {
            initial_res: Resolution { width, height },
            pixel_format,
            name,
        }
    }
}

impl ReadMessage for ServerInit {
    fn read_from<'a, R>(stream: &'a mut R) -> BoxFuture<'a, Result<Self, ProtocolError>>
    where
        R: AsyncRead + Unpin + Send,
    {
        async move {
            let initial_res = Resolution::read_from(stream).await?;
            let pixel_format = PixelFormat::read_from(stream).await?;
            
            let name_len = stream.read_u32().await?;
            let mut name_bytes = bounded_buf("desktop name", name_len.into(), MAX_TEXT_BYTES)?;
            stream.read_exact(&mut name_bytes).await?;
            
            let name = String::from_utf8(name_bytes)
                .map_err(|_| ProtocolError::InvalidTextEncoding)?;
            
            Ok(ServerInit {
                initial_res,
                pixel_format,
                name,
            })
        }
        .boxed()
    }
}

impl WriteMessage for ServerInit {
    fn write_to<'a, W>(self, stream: &'a mut W) -> BoxFuture<'a, Result<(), ProtocolError>>
    where
        W: AsyncWrite + Unpin + Send,
    {
        async move {
            self.initial_res.write_to(stream).await?;
            self.pixel_format.write_to(stream).await?;

            // TODO: cast properly
            stream.write_u32(self.name.len() as u32).await?;
            stream.write_all(self.name.as_bytes()).await?;

            Ok(())
        }
        .boxed()
    }
}

pub const FRAMEBUFFER_UPDATE_MESSAGE_TYPE: u8 = 0;
pub const SET_COLOR_MAP_ENTRIES_MESSAGE_TYPE: u8 = 1;
pub const BELL_MESSAGE_TYPE: u8 = 2;
pub const SERVER_CUT_TEXT_MESSAGE_TYPE: u8 = 3;

pub enum _ServerMessage {
    FramebufferUpdate(FramebufferUpdate),
    SetColorMapEntries(SetColorMapEntries),
    Bell,
    ServerCutText(CutText),
}

pub struct FramebufferUpdate {
    rectangles: Vec<Rectangle>,
}

pub struct FramebufferUpdateEncoded {
    pub rectangles: Vec<RectangleEncoded>,
}

impl FramebufferUpdate {
    pub fn new(rectangles: Vec<Rectangle>) -> Self {
        FramebufferUpdate { rectangles }
    }

    pub fn transform(&self, input_pf: &PixelFormat, output_pf: &PixelFormat) -> Self {
        let mut rectangles = Vec::new();

        for r in self.rectangles.iter() {
            rectangles.push(r.transform(input_pf, output_pf));
        }

        FramebufferUpdate { rectangles }
    }
}

#[derive(Debug, Copy, Clone)]
pub struct Position {
    pub x: u16,
    pub y: u16,
}

impl ReadMessage for Position {
    fn read_from<'a, R>(stream: &'a mut R) -> BoxFuture<'a, Result<Self, ProtocolError>>
    where
        R: AsyncRead + Unpin + Send,
    {
        async {
            let x = stream.read_u16().await?;
            let y = stream.read_u16().await?;

            Ok(Position { x, y })
        }
        .boxed()
    }
}

impl WriteMessage for Position {
    fn write_to<'a, W>(self, stream: &'a mut W) -> BoxFuture<'a, Result<(), ProtocolError>>
    where
        W: AsyncWrite + Unpin + Send,
    {
        async move {
            stream.write_u16(self.x).await?;
            stream.write_u16(self.y).await?;
            Ok(())
        }
        .boxed()
    }
}

#[derive(Debug, Copy, Clone)]
pub struct Resolution {
    pub width: u16,
    pub height: u16,
}

impl ReadMessage for Resolution {
    fn read_from<'a, R>(stream: &'a mut R) -> BoxFuture<'a, Result<Self, ProtocolError>>
    where
        R: AsyncRead + Unpin + Send,
    {
        async {
            let width = stream.read_u16().await?;
            let height = stream.read_u16().await?;

            Ok(Resolution { width, height })
        }
        .boxed()
    }
}

impl WriteMessage for Resolution {
    fn write_to<'a, W>(self, stream: &'a mut W) -> BoxFuture<'a, Result<(), ProtocolError>>
    where
        W: AsyncWrite + Unpin + Send,
    {
        async move {
            stream.write_u16(self.width).await?;
            stream.write_u16(self.height).await?;
            Ok(())
        }
        .boxed()
    }
}

pub struct Rectangle {
    position: Position,
    dimensions: Resolution,
    data: Box<dyn Encoding>,
}

/// A rectangle that has been encoded into a byte vector. Used on the client side.
#[derive(Debug)]
pub struct RectangleEncoded {
    pub position: Position,
    pub dimensions: Resolution,
    pub encoding_type: EncodingType,
    pub data: Vec<u8>,
}

impl Rectangle {
    pub fn new(x: u16, y: u16, width: u16, height: u16, data: Box<dyn Encoding>) -> Self {
        Rectangle {
            position: Position { x, y },
            dimensions: Resolution { width, height },
            data,
        }
    }

    pub fn transform(&self, input_pf: &PixelFormat, output_pf: &PixelFormat) -> Self {
        Rectangle {
            position: self.position,
            dimensions: self.dimensions,
            data: self.data.transform(input_pf, output_pf),
        }
    }
}

impl WriteMessage for Rectangle {
    fn write_to<'a, W>(self, stream: &'a mut W) -> BoxFuture<'a, Result<(), ProtocolError>>
    where
        W: AsyncWrite + Unpin + Send,
    {
        async move {
            let encoding_type: i32 = self.data.get_type().into();

            stream.write_u16(self.position.x).await?;
            stream.write_u16(self.position.y).await?;
            stream.write_u16(self.dimensions.width).await?;
            stream.write_u16(self.dimensions.height).await?;
            stream.write_i32(encoding_type).await?;

            let data = self.data.encode();
            stream.write_all(data).await?;

            Ok(())
        }
        .boxed()
    }
}

impl ReadMessage for RectangleEncoded {
    fn read_from<'a, R>(stream: &'a mut R) -> BoxFuture<'a, Result<Self, ProtocolError>>
    where
        R: AsyncRead + Unpin + Send,
    {
        async move {
            let x = stream.read_u16().await?;
            let y = stream.read_u16().await?;
            let width = stream.read_u16().await?;
            let height = stream.read_u16().await?;

            let encoding_type = EncodingType::from(stream.read_i32().await?);

            let position = Position { x, y };
            let dimensions = Resolution { width, height };

            let data = match encoding_type {
                EncodingType::Raw => {
                    let mut data = vec![0u8; width as usize * height as usize * 4];
                    stream.read_exact(&mut data).await?;
                    data
                }
                EncodingType::QemuExtendedKeyEvents => {
                    // todo!("extended key events: pos={:?}, dim={:?}", position, dimensions);

                    // https://vncdotool.readthedocs.io/en/0.8.0/rfbproto.html#qemu-extended-key-event-psuedo-encoding
                    // If a server wishes to receive raw keycodes it will send a FrameBufferUpdate with the matching psuedo-encoding and the num-rectanges field set to 1, however, no rectanges will actually be sent. 
                    vec![]
                }
                EncodingType::ExtendedDesktopSize => {
                    // https://vncdotool.readthedocs.io/en/0.8.0/rfbproto.html#extendeddesktopsize-pseudo-encoding
                    // todo!("extended desktop size: pos={:?}, dim={:?}", position, dimensions);

                    let number_of_screens = stream.read_u8().await?;

                    // padding
                    let mut padding = [0u8; 3];
                    stream.read_exact(&mut padding).await?;

                    let mut data = vec![0u8; number_of_screens as usize * 16];
                    stream.read_exact(&mut data).await?;
                    data
                }
                ref other => {
                    unimplemented!("Unsupported encoding type: {:?} [width: {}, height: {}]", other, width, height);
                    // warn!("Unsupported encoding type: {:?} [width: {}, height: {}]", other, width, height);
                    // vec![]
                }
            };

            Ok(RectangleEncoded {
                position,
                dimensions,
                encoding_type,
                data,
            })
        }
        .boxed()
    }
}

// No. of bytes 	Type 	Description
// 4 	U32 	id
// 2 	U16 	x-position
// 2 	U16 	y-position
// 2 	U16 	width
// 2 	U16 	height
// 4 	U32 	flags
#[derive(Debug, Copy, Clone)]
pub struct Screen {
    pub id: u32,
    pub position: Position,
    pub dimensions: Resolution,
    pub flags: u32,
}

impl ReadMessage for Screen {
    fn read_from<'a, R>(stream: &'a mut R) -> BoxFuture<'a, Result<Self, ProtocolError>>
    where
        R: AsyncRead + Unpin + Send,
    {
        async move {
            let id = stream.read_u32().await?;
            let x = stream.read_u16().await?;
            let y = stream.read_u16().await?;
            let width = stream.read_u16().await?;
            let height = stream.read_u16().await?;
            let flags = stream.read_u32().await?;

            Ok(Screen { id, position: Position { x, y }, dimensions: Resolution { width, height }, flags })
        }
        .boxed()
    }
}

impl WriteMessage for Screen {
    fn write_to<'a, W>(self, stream: &'a mut W) -> BoxFuture<'a, Result<(), ProtocolError>>
    where
        W: AsyncWrite + Unpin + Send,
    {
        async move {
            stream.write_u32(self.id).await?;
            self.position.write_to(stream).await?;
            self.dimensions.write_to(stream).await?;
            stream.write_u32(self.flags).await?;
            Ok(())
        }
        .boxed()
    }
}

impl WriteMessage for FramebufferUpdate {
    fn write_to<'a, W>(self, stream: &'a mut W) -> BoxFuture<'a, Result<(), ProtocolError>>
    where
        W: AsyncWrite + Unpin + Send,
    {
        async move {
            // TODO: type function?
            stream.write_u8(0).await?;

            // 1 byte of padding
            stream.write_u8(0).await?;

            let n_rect = self.rectangles.len() as u16;
            stream.write_u16(n_rect).await?;

            for r in self.rectangles.into_iter() {
                r.write_to(stream).await?;
            }

            Ok(())
        }
        .boxed()
    }
}

impl ReadMessage for FramebufferUpdateEncoded {
    fn read_from<'a, R>(stream: &'a mut R) -> BoxFuture<'a, Result<Self, ProtocolError>>
    where
        R: AsyncRead + Unpin + Send,
    {
        async move {
            // Read message type (0) and padding byte
            let message_type = stream.read_u8().await?;  // message type
            stream.read_u8().await?;  // padding

            if message_type != 0 {
                // TODO: This should really be UnknownServerMessageType
                return Err(ProtocolError::UnknownServerMessageType(message_type));
            }

            let n_rect = stream.read_u16().await?;
            let mut rectangles = Vec::with_capacity(n_rect as usize);

            for _ in 0..n_rect {
                let rect = RectangleEncoded::read_from(stream).await?;
                rectangles.push(rect);
            }

            Ok(FramebufferUpdateEncoded { rectangles })
        }
        .boxed()
    }
}

#[derive(Debug)]
pub struct SetColorMapEntries {
    _colors: Vec<_ColorMapEntry>,
}

#[derive(Debug)]
pub struct _ColorMapEntry {
    _color: u16,
    _red: u16,
    _blue: u16,
    _green: u16,
}

// TODO: only ISO 8859-1 (Latin-1) text supported
// used for client and server
#[derive(Debug)]
pub struct CutText {
    _text: String,
}

// Section 7.4
#[derive(Debug, Clone, PartialEq)]
pub struct PixelFormat {
    pub bits_per_pixel: u8, // TODO: must be 8, 16, or 32
    pub depth: u8,          // TODO: must be < bits_per_pixel
    pub big_endian: bool,
    pub color_spec: ColorSpecification,
}

impl PixelFormat {
    /// Constructor for a PixelFormat that uses a color format to specify colors.
    pub fn new_colorformat(
        bbp: u8,
        depth: u8,
        big_endian: bool,
        red_shift: u8,
        red_max: u16,
        green_shift: u8,
        green_max: u16,
        blue_shift: u8,
        blue_max: u16,
    ) -> Self {
        PixelFormat {
            bits_per_pixel: bbp,
            depth,
            big_endian,
            color_spec: ColorSpecification::ColorFormat(ColorFormat {
                red_max,
                green_max,
                blue_max,
                red_shift,
                green_shift,
                blue_shift,
            }),
        }
    }

    /// Returns true if the pixel format is RGB888 (8-bits per color and 32 bits per pixel).
    pub fn is_rgb_888(&self) -> bool {
        if self.bits_per_pixel != rgb_888::BITS_PER_PIXEL || self.depth != rgb_888::DEPTH {
            return false;
        }

        match &self.color_spec {
            ColorSpecification::ColorFormat(cf) => {
                (cf.red_max == rgb_888::MAX_VALUE)
                    && (cf.green_max == rgb_888::MAX_VALUE)
                    && (cf.blue_max == rgb_888::MAX_VALUE)
                    && (rgb_888::valid_shift(cf.red_shift))
                    && (rgb_888::valid_shift(cf.green_shift))
                    && (rgb_888::valid_shift(cf.blue_shift))
            }
            ColorSpecification::ColorMap(_) => false,
        }
    }
}

impl ReadMessage for PixelFormat {
    fn read_from<'a, R>(stream: &'a mut R) -> BoxFuture<'a, Result<Self, ProtocolError>>
    where
        R: AsyncRead + Unpin + Send,
    {
        async {
            let bits_per_pixel = stream.read_u8().await?;
            let depth = stream.read_u8().await?;
            let be_flag = stream.read_u8().await?;
            let big_endian = match be_flag {
                0 => false,
                _ => true,
            };
            let color_spec = ColorSpecification::read_from(stream).await?;

            // 3 bytes of padding
            let mut buf = [0u8; 3];
            stream.read_exact(&mut buf).await?;

            Ok(Self {
                bits_per_pixel,
                depth,
                big_endian,
                color_spec,
            })
        }
        .boxed()
    }
}

impl WriteMessage for PixelFormat {
    fn write_to<'a, W>(self, stream: &'a mut W) -> BoxFuture<'a, Result<(), ProtocolError>>
    where
        W: AsyncWrite + Unpin + Send,
    {
        async move {
            stream.write_u8(self.bits_per_pixel).await?;
            stream.write_u8(self.depth).await?;
            stream.write_u8(if self.big_endian { 1 } else { 0 }).await?;
            self.color_spec.write_to(stream).await?;

            // 3 bytes of padding
            let buf = [0u8; 3];
            stream.write_all(&buf).await?;

            Ok(())
        }
        .boxed()
    }
}

#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)]
pub enum ColorSpecification {
    ColorFormat(ColorFormat),
    ColorMap(ColorMap), // TODO: implement
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColorFormat {
    // TODO: maxes must be 2^N - 1 for N bits per color
    pub red_max: u16,
    pub green_max: u16,
    pub blue_max: u16,
    pub red_shift: u8,
    pub green_shift: u8,
    pub blue_shift: u8,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColorMap {}

impl ReadMessage for ColorSpecification {
    fn read_from<'a, R>(stream: &'a mut R) -> BoxFuture<'a, Result<Self, ProtocolError>>
    where
        R: AsyncRead + Unpin + Send,
    {
        async {
            let tc_flag = stream.read_u8().await?;
            match tc_flag {
                0 => {
                    // ColorMap. An error, not a panic: these bytes are the
                    // peer's, and the client is linked into apps.
                    Err(ProtocolError::ColorMapUnsupported)
                }
                _ => {
                    // ColorFormat
                    let red_max = stream.read_u16().await?;
                    let green_max = stream.read_u16().await?;
                    let blue_max = stream.read_u16().await?;

                    let red_shift = stream.read_u8().await?;
                    let green_shift = stream.read_u8().await?;
                    let blue_shift = stream.read_u8().await?;

                    Ok(ColorSpecification::ColorFormat(ColorFormat {
                        red_max,
                        green_max,
                        blue_max,
                        red_shift,
                        green_shift,
                        blue_shift,
                    }))
                }
            }
        }
        .boxed()
    }
}

impl WriteMessage for ColorSpecification {
    fn write_to<'a, W>(self, stream: &'a mut W) -> BoxFuture<'a, Result<(), ProtocolError>>
    where
        W: AsyncWrite + Unpin + Send,
    {
        async move {
            match self {
                ColorSpecification::ColorFormat(cf) => {
                    stream.write_u8(1).await?; // true color
                    stream.write_u16(cf.red_max).await?;
                    stream.write_u16(cf.green_max).await?;
                    stream.write_u16(cf.blue_max).await?;

                    stream.write_u8(cf.red_shift).await?;
                    stream.write_u8(cf.green_shift).await?;
                    stream.write_u8(cf.blue_shift).await?;
                }
                ColorSpecification::ColorMap(_cm) => {
                    unimplemented!()
                }
            };

            Ok(())
        }
        .boxed()
    }
}

// Section 7.5
pub enum ClientMessage {
    SetPixelFormat(PixelFormat),
    SetEncodings(Vec<EncodingType>),
    FramebufferUpdateRequest(FramebufferUpdateRequest),
    KeyEvent(KeyEvent),
    PointerEvent(PointerEvent),
    ClientCutText(String),
    SetDesktopSize(SetDesktopSize),
}

pub const SET_PIXEL_FORMAT_MESSAGE_TYPE: u8 = 0;
pub const SET_ENCODINGS_MESSAGE_TYPE: u8 = 2;
pub const FRAMEBUFFER_UPDATE_REQUEST_MESSAGE_TYPE: u8 = 3;
pub const KEY_EVENT_MESSAGE_TYPE: u8 = 4;
pub const POINTER_EVENT_MESSAGE_TYPE: u8 = 5;
pub const CLIENT_CUT_TEXT_MESSAGE_TYPE: u8 = 6;
pub const SET_DESKTOP_SIZE_MESSAGE_TYPE: u8 = 251;
pub const QEMU_CLIENT_MESSAGE_TYPE: u8 = 255;

impl ReadMessage for ClientMessage {
    fn read_from<'a, R>(stream: &'a mut R) -> BoxFuture<'a, Result<ClientMessage, ProtocolError>>
    where
        R: AsyncRead + Unpin + Send,
    {
        async {
            let t = stream.read_u8().await?;
            let res = match t {
                SET_PIXEL_FORMAT_MESSAGE_TYPE => {
                    // SetPixelFormat
                    let mut padding = [0u8; 3];
                    stream.read_exact(&mut padding).await?;
                    let pixel_format = PixelFormat::read_from(stream).await?;
                    Ok(ClientMessage::SetPixelFormat(pixel_format))
                }

                SET_ENCODINGS_MESSAGE_TYPE => {
                    // SetEncodings
                    stream.read_u8().await?; // 1 byte of padding
                    let num_encodings = stream.read_u16().await?;

                    // TODO: what to do if num_encodings is 0

                    let mut encodings = Vec::new();
                    for _ in 0..num_encodings {
                        let e: EncodingType = stream.read_i32().await?.into();
                        encodings.push(e);
                    }

                    Ok(ClientMessage::SetEncodings(encodings))
                }

                FRAMEBUFFER_UPDATE_REQUEST_MESSAGE_TYPE => {
                    // FramebufferUpdateRequest
                    let incremental = match stream.read_u8().await? {
                        0 => false,
                        _ => true,
                    };
                    let position = Position::read_from(stream).await?;
                    let resolution = Resolution::read_from(stream).await?;

                    let fbu_req = FramebufferUpdateRequest {
                        incremental,
                        position,
                        resolution,
                    };

                    Ok(ClientMessage::FramebufferUpdateRequest(fbu_req))
                }

                KEY_EVENT_MESSAGE_TYPE => {
                    // KeyEvent
                    let is_pressed = match stream.read_u8().await? {
                        0 => false,
                        _ => true,
                    };

                    // 2 bytes of padding
                    stream.read_u16().await?;

                    let keysym_raw = stream.read_u32().await?;
                    let keysym = KeySym::try_from(keysym_raw)?;

                    let key_event = KeyEvent {
                        is_pressed,
                        keysym,
                        keysym_raw,
                    };

                    Ok(ClientMessage::KeyEvent(key_event))
                }

                POINTER_EVENT_MESSAGE_TYPE => {
                    // PointerEvent
                    let pointer_event = PointerEvent::read_from(stream).await?;
                    Ok(ClientMessage::PointerEvent(pointer_event))
                }

                CLIENT_CUT_TEXT_MESSAGE_TYPE => {
                    // ClientCutText

                    // 3 bytes of padding
                    let mut padding = [0u8; 3];
                    stream.read_exact(&mut padding).await?;

                    let len = stream.read_u32().await?;
                    let mut buf: Vec<u8> = Vec::with_capacity(len as usize);
                    stream.read_exact(&mut buf).await?;

                    // TODO: The encoding RFB uses is ISO 8859-1 (Latin-1), which is a subset of
                    // utf-8. Determine if this is the right approach.
                    let text =
                        String::from_utf8(buf).map_err(|_| ProtocolError::InvalidTextEncoding)?;

                    Ok(ClientMessage::ClientCutText(text))
                }

                SET_DESKTOP_SIZE_MESSAGE_TYPE => {
                    stream.read_u8().await?; // 1 byte of padding
                    let resolution = Resolution::read_from(stream).await?;
                    let number_of_screens = stream.read_u8().await?;
                    stream.read_u8().await?; // 1 byte of padding
                    let mut screens = Vec::with_capacity(number_of_screens as usize);
                    for _ in 0..number_of_screens {
                        screens.push(Screen::read_from(stream).await?);
                    }
                    Ok(ClientMessage::SetDesktopSize(SetDesktopSize { resolution, screens }))
                }

                QEMU_CLIENT_MESSAGE_TYPE => {
                    // QEMU Client Message
                    unimplemented!("QEMU Client Message");
                }

                unknown => Err(ProtocolError::UnknownClientMessageType(unknown)),
            };

            res
        }
        .boxed()
    }
}

impl WriteMessage for ClientMessage {
    fn write_to<'a, W>(self, stream: &'a mut W) -> BoxFuture<'a, Result<(), ProtocolError>>
    where
        W: AsyncWrite + Unpin + Send,
    {
        async move {
            match self {
                ClientMessage::SetPixelFormat(pixel_format) => {
                    stream.write_u8(0).await?; // message type
                    stream.write_all(&[0u8; 3]).await?; // 3 bytes padding
                    pixel_format.write_to(stream).await?;
                }

                ClientMessage::SetEncodings(encodings) => {
                    stream.write_u8(2).await?; // message type
                    stream.write_u8(0).await?; // 1 byte padding
                    stream.write_u16(encodings.len() as u16).await?;
                    for encoding in encodings {
                        stream.write_i32(encoding.into()).await?;
                    }
                }

                ClientMessage::FramebufferUpdateRequest(req) => {
                    stream.write_u8(3).await?; // message type
                    stream.write_u8(req.incremental as u8).await?;
                    req.position.write_to(stream).await?;
                    req.resolution.write_to(stream).await?;
                }

                ClientMessage::KeyEvent(key_event) => {
                    stream.write_u8(4).await?; // message type
                    stream.write_u8(key_event.is_pressed as u8).await?;
                    stream.write_u16(0).await?; // 2 bytes padding
                    stream.write_u32(key_event.keysym_raw).await?;
                }

                ClientMessage::PointerEvent(pointer_event) => {
                    stream.write_u8(5).await?; // message type
                    stream.write_u8(pointer_event.pressed.bits()).await?;
                    pointer_event.position.write_to(stream).await?;
                }

                ClientMessage::ClientCutText(text) => {
                    stream.write_u8(6).await?; // message type
                    stream.write_all(&[0u8; 3]).await?; // 3 bytes padding
                    stream.write_u32(text.len() as u32).await?;
                    stream.write_all(text.as_bytes()).await?;
                }

                ClientMessage::SetDesktopSize(req) => {
                    stream.write_u8(SET_DESKTOP_SIZE_MESSAGE_TYPE).await?;
                    stream.write_u8(0).await?; // 1 byte padding
                    req.resolution.write_to(stream).await?;
                    stream.write_u8(req.screens.len() as u8).await?;
                    stream.write_u8(0).await?; // 1 byte padding
                    for screen in req.screens {
                        screen.write_to(stream).await?;
                    }
                }
            }

            Ok(())
        }
        .boxed()
    }
}

/// A client's request to change the desktop size (ExtendedDesktopSize
/// SetDesktopSize). Only send it after the server has sent an
/// ExtendedDesktopSize rectangle, which is how it says it supports it; the
/// server answers with one whose `position.y` is the status (0 = done).
#[derive(Debug)]
pub struct SetDesktopSize {
    pub resolution: Resolution,
    pub screens: Vec<Screen>,
}

#[derive(Debug)]
#[allow(dead_code)]
pub struct FramebufferUpdateRequest {
    pub incremental: bool,
    pub position: Position,
    pub resolution: Resolution,
}

#[derive(Debug, Copy, Clone)]
pub struct KeyEvent {
    pub is_pressed: bool,
    pub keysym: KeySym,
    pub keysym_raw: u32,
}

impl KeyEvent {
    pub fn keysym_raw(&self) -> u32 {
        self.keysym_raw
    }

    pub fn keysym(&self) -> KeySym {
        self.keysym
    }

    pub fn is_pressed(&self) -> bool {
        self.is_pressed
    }
}

bitflags! {
    #[derive(Debug)]
    pub struct MouseButtons: u8 {
        const LEFT = 1 << 0;
        const MIDDLE = 1 << 1;
        const RIGHT = 1 << 2;
        const SCROLL_A = 1 << 3;
        const SCROLL_B = 1 << 4;
        const SCROLL_C = 1 << 5;
        const SCROLL_D = 1 << 6;
    }
}

#[derive(Debug)]
#[allow(dead_code)]
pub struct PointerEvent {
    pub position: Position,
    pub pressed: MouseButtons,
}

impl ReadMessage for PointerEvent {
    fn read_from<'a, R>(stream: &'a mut R) -> BoxFuture<'a, Result<Self, ProtocolError>>
    where
        R: AsyncRead + Unpin + Send,
    {
        async {
            let button_mask = stream.read_u8().await?;
            let pressed = MouseButtons::from_bits_truncate(button_mask);
            let position = Position::read_from(stream).await?;

            Ok(PointerEvent { position, pressed })
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set_desktop_size_1920x1080() -> ClientMessage {
        ClientMessage::SetDesktopSize(SetDesktopSize {
            resolution: Resolution { width: 1920, height: 1080 },
            screens: vec![Screen {
                id: 0,
                position: Position { x: 0, y: 0 },
                dimensions: Resolution { width: 1920, height: 1080 },
                flags: 0,
            }],
        })
    }

    // RFB ExtendedDesktopSize: SetDesktopSize is message type 251, then pad,
    // width, height, screen count, pad, and 16 bytes per screen.
    #[tokio::test]
    async fn set_desktop_size_wire_format() {
        let mut wire = Vec::new();
        set_desktop_size_1920x1080().write_to(&mut wire).await.unwrap();
        let mut want = vec![251u8, 0];
        want.extend_from_slice(&1920u16.to_be_bytes());
        want.extend_from_slice(&1080u16.to_be_bytes());
        want.extend_from_slice(&[1, 0]);
        want.extend_from_slice(&0u32.to_be_bytes()); // id
        want.extend_from_slice(&[0, 0, 0, 0]); // x, y
        want.extend_from_slice(&1920u16.to_be_bytes());
        want.extend_from_slice(&1080u16.to_be_bytes());
        want.extend_from_slice(&0u32.to_be_bytes()); // flags
        assert_eq!(wire, want);
    }

    #[tokio::test]
    async fn set_desktop_size_round_trips() {
        let mut wire = Vec::new();
        set_desktop_size_1920x1080().write_to(&mut wire).await.unwrap();
        let mut r: &[u8] = &wire;
        let ClientMessage::SetDesktopSize(m) = ClientMessage::read_from(&mut r).await.unwrap() else {
            panic!("expected SetDesktopSize");
        };
        assert_eq!((m.resolution.width, m.resolution.height), (1920, 1080));
        assert_eq!(m.screens.len(), 1);
        assert_eq!((m.screens[0].dimensions.width, m.screens[0].dimensions.height), (1920, 1080));
        assert!(r.is_empty(), "read must consume the whole message");
    }
}
