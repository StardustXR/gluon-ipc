use std::{
	os::fd::{BorrowedFd, OwnedFd},
	string::FromUtf8Error,
};

use strong_ipc::{FdVec, Message, Ref};
use thiserror::Error;

use crate::ToRef;

/// A descriptor waiting to go out on a message.
///
/// [`Message`] only accepts an `OwnedFd` or a `Ref`, so a borrowed fd is duplicated when
/// it is written. The kernel dups again out of `SCM_RIGHTS` at send time either way, so
/// this costs one extra `dup` on the borrowed path and nothing on the owned one.
enum Attachment {
	Fd(OwnedFd),
	Ref(Ref),
}

pub struct DataBuilder {
	/// starts with four zero bytes reserved for the transaction code, patched in by
	/// [`DataBuilder::finish`] so the code never costs a second buffer or a copy
	data: Vec<u8>,
	fds: Vec<Attachment>,
}

pub struct DataReader {
	/// owned rather than borrowed from the receive buffer: a [`DataReader`] outlives the
	/// handler call when it travels through [`ReturnHandler`]'s channel to a waiting
	/// proxy method
	data: Vec<u8>,
	cursor: usize,
	fds: std::vec::IntoIter<OwnedFd>,
}

impl Default for DataBuilder {
	fn default() -> Self {
		Self::new()
	}
}
impl DataBuilder {
	pub fn new() -> Self {
		Self {
			data: vec![0; size_of::<u32>()],
			fds: Vec::new(),
		}
	}
	/// Seals this payload into a message carrying `code`.
	pub fn finish(self, code: u32) -> Message {
		let Self { mut data, fds } = self;
		data[..size_of::<u32>()].copy_from_slice(&code.to_le_bytes());
		let mut message = Message::from_data(data);
		for fd in fds {
			match fd {
				Attachment::Fd(fd) => message.add_fd(fd),
				Attachment::Ref(node_ref) => message.add_ref(&node_ref),
			}
		}
		message
	}
}
impl Sink for DataBuilder {
	#[inline]
	fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), WriteError> {
		self.data.extend_from_slice(bytes);
		Ok(())
	}
	/// Duplicates `fd` — see [`Attachment`]. Prefer [`Sink::write_owned_fd`].
	fn write_fd(&mut self, fd: BorrowedFd<'_>) -> Result<(), WriteError> {
		let fd = fd.try_clone_to_owned().map_err(WriteError::DupFd)?;
		self.fds.push(Attachment::Fd(fd));
		Ok(())
	}
	fn write_owned_fd(&mut self, fd: OwnedFd) -> Result<(), WriteError> {
		self.fds.push(Attachment::Fd(fd));
		Ok(())
	}
	fn write_ref(&mut self, node_ref: &impl ToRef) -> Result<(), WriteError> {
		self.fds.push(Attachment::Ref(node_ref.to_ref()));
		Ok(())
	}
}

/// encodes a value on its own instead of as a message, for bytes that live somewhere other
/// than a socket like a buf's file or a log on disk
///
/// descriptors only travel alongside a message, never inside its bytes, so writing one
/// here is [`WriteError::DescriptorsInBytes`]
#[derive(Default)]
pub struct BareBuilder {
	data: Vec<u8>,
}
impl BareBuilder {
	pub fn new() -> Self {
		Self::default()
	}
	/// writes into an old buffer, so encoding the same kind of value over and over doesn't
	/// allocate every time
	///
	/// whatever was in `data` is dropped, only its capacity is kept
	pub fn reuse(mut data: Vec<u8>) -> Self {
		data.clear();
		Self { data }
	}
	/// the encoded value, in the same format a message payload uses
	pub fn into_bytes(self) -> Vec<u8> {
		self.data
	}
}
impl Sink for BareBuilder {
	#[inline]
	fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), WriteError> {
		self.data.extend_from_slice(bytes);
		Ok(())
	}
	fn write_fd(&mut self, _fd: BorrowedFd<'_>) -> Result<(), WriteError> {
		Err(WriteError::DescriptorsInBytes)
	}
	fn write_owned_fd(&mut self, _fd: OwnedFd) -> Result<(), WriteError> {
		Err(WriteError::DescriptorsInBytes)
	}
	fn write_ref(&mut self, _node_ref: &impl ToRef) -> Result<(), WriteError> {
		Err(WriteError::DescriptorsInBytes)
	}
}

impl DataReader {
	/// reads back a value encoded by a [`BareBuilder`], from wherever those bytes were kept
	///
	/// there's no code header to skip and no descriptors, so reading an fd or ref from this
	/// is [`ReadError::MissingDescriptor`]
	pub fn from_bytes(data: Vec<u8>) -> Self {
		Self {
			data,
			cursor: 0,
			fds: Vec::new().into_iter(),
		}
	}
	/// hands the buffer back once you're done reading, so the next read or a
	/// [`BareBuilder::reuse`] can reuse its allocation
	pub fn into_bytes(self) -> Vec<u8> {
		self.data
	}

	/// Splits a received message into its transaction code and a reader over the rest.
	pub fn from_wire(data: &[u8], fds: FdVec) -> Result<(u32, Self), ReadError> {
		let code = data
			.get(..size_of::<u32>())
			.and_then(|b| b.try_into().ok())
			.map(u32::from_le_bytes)
			.ok_or(ReadError::NotEnoughBytes)?;
		Ok((
			code,
			Self {
				data: data.to_vec(),
				cursor: size_of::<u32>(),
				fds: fds.into_vec().into_iter(),
			},
		))
	}

	/// a length prefix is untrusted, so preallocate no more elements than there are bytes left
	#[inline]
	pub(crate) fn capacity_for(&self, len: u32) -> usize {
		(len as usize).min(self.data.len() - self.cursor)
	}

	#[inline]
	fn read_bytes(&mut self, len: usize) -> Result<&[u8], ReadError> {
		let end = self
			.cursor
			.checked_add(len)
			.ok_or(ReadError::NotEnoughBytes)?;
		let bytes = self
			.data
			.get(self.cursor..end)
			.ok_or(ReadError::NotEnoughBytes)?;
		self.cursor = end;
		Ok(bytes)
	}
}

/// somewhere a value can be written to, a message, bare bytes, or a buf's file
pub trait Sink {
	fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), WriteError>;
	fn write_fd(&mut self, fd: BorrowedFd<'_>) -> Result<(), WriteError>;
	fn write_owned_fd(&mut self, fd: OwnedFd) -> Result<(), WriteError>;
	fn write_ref(&mut self, node_ref: &impl ToRef) -> Result<(), WriteError>;

	fn write_str(&mut self, str: &str) -> Result<(), WriteError> {
		let len = u32::try_from(str.len()).map_err(|_| WriteError::StringToLong)?;
		self.write_u32(len)?;
		self.write_bytes(str.as_bytes())
	}
	fn write_bool(&mut self, bool: bool) -> Result<(), WriteError> {
		self.write_u8(bool as u8)
	}
	fn write_f64(&mut self, float: f64) -> Result<(), WriteError> {
		self.write_bytes(&float.to_le_bytes())
	}
	fn write_f32(&mut self, float: f32) -> Result<(), WriteError> {
		self.write_bytes(&float.to_le_bytes())
	}
	fn write_u64(&mut self, int: u64) -> Result<(), WriteError> {
		self.write_bytes(&int.to_le_bytes())
	}
	fn write_i64(&mut self, int: i64) -> Result<(), WriteError> {
		self.write_bytes(&int.to_le_bytes())
	}
	fn write_u32(&mut self, int: u32) -> Result<(), WriteError> {
		self.write_bytes(&int.to_le_bytes())
	}
	fn write_i32(&mut self, int: i32) -> Result<(), WriteError> {
		self.write_bytes(&int.to_le_bytes())
	}
	fn write_u16(&mut self, int: u16) -> Result<(), WriteError> {
		self.write_bytes(&int.to_le_bytes())
	}
	fn write_i16(&mut self, int: i16) -> Result<(), WriteError> {
		self.write_bytes(&int.to_le_bytes())
	}
	fn write_u8(&mut self, int: u8) -> Result<(), WriteError> {
		self.write_bytes(&[int])
	}
	fn write_i8(&mut self, int: i8) -> Result<(), WriteError> {
		self.write_bytes(&int.to_le_bytes())
	}
}
#[derive(Debug, Error)]
pub enum WriteError {
	#[error("String is longer than u32::MAX bytes")]
	StringToLong,
	#[error("List is longer than u32::MAX items")]
	ListToLong,
	#[error("Could not duplicate borrowed fd: {0}")]
	DupFd(#[source] std::io::Error),
	#[error("Descriptors can't be encoded into bare bytes")]
	DescriptorsInBytes,
	#[error("Could not make buf: {0}")]
	Buf(#[from] crate::BufError),
}

impl DataReader {
	pub fn read_string(&mut self) -> Result<String, ReadError> {
		let len = self.read_u32()?;
		let data = self.read_bytes(len as usize)?;
		Ok(String::from_utf8(data.to_vec())?)
	}
	/// [`DataReader::read_string`] into `out`'s existing allocation
	pub fn read_string_into(&mut self, out: &mut String) -> Result<(), ReadError> {
		let len = self.read_u32()?;
		let data = self.read_bytes(len as usize)?;
		let mut bytes = std::mem::take(out).into_bytes();
		bytes.clear();
		bytes.extend_from_slice(data);
		*out = String::from_utf8(bytes)?;
		Ok(())
	}
	#[inline]
	pub fn read_f64(&mut self) -> Result<f64, ReadError> {
		let bytes = self.read_bytes(size_of::<f64>())?;
		Ok(f64::from_le_bytes(
			bytes.try_into().map_err(|_| ReadError::NotEnoughBytes)?,
		))
	}
	#[inline]
	pub fn read_f32(&mut self) -> Result<f32, ReadError> {
		let bytes = self.read_bytes(size_of::<f32>())?;
		Ok(f32::from_le_bytes(
			bytes.try_into().map_err(|_| ReadError::NotEnoughBytes)?,
		))
	}
	#[inline]
	pub fn read_bool(&mut self) -> Result<bool, ReadError> {
		Ok(self.read_u8()? != 0)
	}
	pub fn read_fd(&mut self) -> Result<OwnedFd, ReadError> {
		self.fds.next().ok_or(ReadError::MissingDescriptor)
	}
	pub fn read_ref(&mut self) -> Result<Ref, ReadError> {
		self.read_fd().map(Ref::from_owned_fd)
	}
}

// the ints
impl DataReader {
	#[inline]
	pub fn read_u64(&mut self) -> Result<u64, ReadError> {
		let bytes = self.read_bytes(size_of::<u64>())?;
		Ok(u64::from_le_bytes(
			bytes.try_into().map_err(|_| ReadError::NotEnoughBytes)?,
		))
	}
	#[inline]
	pub fn read_i64(&mut self) -> Result<i64, ReadError> {
		let bytes = self.read_bytes(size_of::<i64>())?;
		Ok(i64::from_le_bytes(
			bytes.try_into().map_err(|_| ReadError::NotEnoughBytes)?,
		))
	}
	#[inline]
	pub fn read_u32(&mut self) -> Result<u32, ReadError> {
		let bytes = self.read_bytes(size_of::<u32>())?;
		Ok(u32::from_le_bytes(
			bytes.try_into().map_err(|_| ReadError::NotEnoughBytes)?,
		))
	}
	#[inline]
	pub fn read_i32(&mut self) -> Result<i32, ReadError> {
		let bytes = self.read_bytes(size_of::<i32>())?;
		Ok(i32::from_le_bytes(
			bytes.try_into().map_err(|_| ReadError::NotEnoughBytes)?,
		))
	}
	#[inline]
	pub fn read_u16(&mut self) -> Result<u16, ReadError> {
		let bytes = self.read_bytes(size_of::<u16>())?;
		Ok(u16::from_le_bytes(
			bytes.try_into().map_err(|_| ReadError::NotEnoughBytes)?,
		))
	}
	#[inline]
	pub fn read_i16(&mut self) -> Result<i16, ReadError> {
		let bytes = self.read_bytes(size_of::<i16>())?;
		Ok(i16::from_le_bytes(
			bytes.try_into().map_err(|_| ReadError::NotEnoughBytes)?,
		))
	}
	#[inline]
	pub fn read_u8(&mut self) -> Result<u8, ReadError> {
		let bytes = self.read_bytes(size_of::<u8>())?;
		Ok(u8::from_le_bytes(
			bytes.try_into().map_err(|_| ReadError::NotEnoughBytes)?,
		))
	}
	#[inline]
	pub fn read_i8(&mut self) -> Result<i8, ReadError> {
		let bytes = self.read_bytes(size_of::<i8>())?;
		Ok(i8::from_le_bytes(
			bytes.try_into().map_err(|_| ReadError::NotEnoughBytes)?,
		))
	}
}

#[derive(Debug, Error)]
pub enum ReadError {
	#[error("Not enough bytes for type")]
	NotEnoughBytes,
	#[error("Message carried fewer descriptors than the schema expects")]
	MissingDescriptor,
	#[error("String data is not valid utf8: {0}")]
	StringNotUtf8(#[from] FromUtf8Error),
	#[error("Unkown enum variant: {0}")]
	UnknownEnumVariant(u16),
	#[error("Bad buf: {0}")]
	Buf(#[from] crate::BufError),
}
