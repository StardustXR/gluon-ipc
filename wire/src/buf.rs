use crate::{Bufferable, Convertable, DataReader, ReadError, Sink, ToRef, WriteError};
use rustix::{
	fs::{FileType, MemfdFlags, OFlags, copy_file_range, fcntl_getfl, fstat, memfd_create},
	io::Errno,
};
use std::{
	fs::File,
	io::{self, ErrorKind},
	marker::PhantomData,
	os::{
		fd::{AsFd, BorrowedFd, OwnedFd},
		unix::fs::FileExt,
	},
	sync::atomic::{Ordering, fence},
};
use thiserror::Error;

/// the contents of a [`Buf`] that's just bytes, not an encoded value
pub enum Raw {}

/// a readable file sent by fd, for data that won't fit in a message
///
/// a static one is meant to be read once, a live one from [`BufWriter::share`] can be
/// rewritten whenever its sender likes and [`Buf::update`] picks that up. anything that only
/// wants the contents right now can read either without caring which it got
///
/// the file isn't sealed, so even a static one can be changed under you if its sender
/// misbehaves. reads use `pread` and never trust the length past what the file actually has,
/// so the worst a peer can do is hand you garbage or a [`BufError`]
pub struct Buf<T = Raw> {
	file: File,
	kind: Kind,
	_t: PhantomData<fn() -> T>,
}

enum Kind {
	Static {
		len: u64,
		read: bool,
	},
	/// the file starts with a header, see [`Header`]
	Live {
		/// generation of the last update, 0 is never written so it's never new
		seen: u64,
		scratch: Vec<u8>,
	},
}
const STATIC_TAG: u8 = 0;
const LIVE_TAG: u8 = 1;

impl<T> Buf<T> {
	/// any fd will do as long as it's a regular file with at least `len` bytes you can read
	pub fn from_fd(fd: impl Into<OwnedFd>, len: u64) -> Result<Self, BufError> {
		let file = File::from(fd.into());
		check(&file, len)?;
		Ok(Self::new_static(file, len))
	}
	fn new_static(file: File, len: u64) -> Self {
		Self {
			file,
			kind: Kind::Static { len, read: false },
			_t: PhantomData,
		}
	}
	fn new_live(file: File) -> Result<Self, BufError> {
		check(&file, Header::SIZE)?;
		Ok(Self {
			file,
			kind: Kind::Live {
				seen: 0,
				scratch: Vec::new(),
			},
			_t: PhantomData,
		})
	}

	#[deprecated(
		since = "0.3.1",
		note = "Live buffers have many Design issues, please use static buffers with an explicit update method call instead."
	)]
	/// whether its sender might change it, so if it's worth calling [`Buf::update`] again
	pub fn is_live(&self) -> bool {
		matches!(self.kind, Kind::Live { .. })
	}
	/// a live one has to ask the file, and it can be different by the time you read it
	pub fn len(&self) -> Result<u64, BufError> {
		match self.kind {
			Kind::Static { len, .. } => Ok(len),
			Kind::Live { .. } => Ok(Header::read(&self.file)?.len),
		}
	}
	pub fn is_empty(&self) -> Result<bool, BufError> {
		Ok(self.len()? == 0)
	}

	pub fn bytes(&self) -> Result<Vec<u8>, BufError> {
		let mut out = Vec::new();
		self.bytes_into(&mut out)?;
		Ok(out)
	}
	/// [`Buf::bytes`] into an old buffer so rereading doesn't allocate
	pub fn bytes_into(&self, out: &mut Vec<u8>) -> Result<(), BufError> {
		match self.kind {
			Kind::Static { len, .. } => read_into(&self.file, 0, len, out),
			Kind::Live { .. } => snapshot(&self.file, out).map(|_| ()),
		}
	}
	/// [`Buf::update`] but just the bytes
	pub fn update_bytes(&mut self, out: &mut Vec<u8>) -> Result<bool, BufError> {
		match &mut self.kind {
			Kind::Static { read: true, .. } => Ok(false),
			Kind::Static { len, read } => {
				*read = true;
				read_into(&self.file, 0, *len, out).map(|_| true)
			}
			Kind::Live { seen, .. } => {
				let generation = Header::read(&self.file)?.generation;
				if generation == *seen || Header::is_mid_write(generation) {
					return Ok(false);
				}
				match snapshot(&self.file, out) {
					Ok(generation) => {
						*seen = generation;
						Ok(true)
					}
					Err(BufError::Busy) => Ok(false),
					Err(e) => {
						*seen = generation;
						Err(e)
					}
				}
			}
		}
	}

	/// writes the contents to the start of `out`, in the kernel when it can so the bytes
	/// never pass through this process
	///
	/// a live one always takes the long way, what the kernel copied couldn't be taken back if
	/// it changed partway
	pub fn copy_to(&self, out: &File) -> Result<(), BufError> {
		let Kind::Static { len, .. } = self.kind else {
			return Ok(out.write_all_at(&self.bytes()?, 0)?);
		};
		let (mut src, mut dst) = (0, 0);
		while src < len {
			let left = usize::try_from(len - src).unwrap_or(usize::MAX);
			match copy_file_range(&self.file, Some(&mut src), out, Some(&mut dst), left) {
				Ok(0) => return Err(BufError::TooShort),
				Ok(_) => {}
				// across filesystems (memfd to disk included) the kernel refuses
				Err(Errno::XDEV | Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) if src == 0 => {
					return Ok(out.write_all_at(&self.bytes()?, 0)?);
				}
				Err(e) => return Err(e.into()),
			}
		}
		Ok(())
	}
}
impl Buf<Raw> {
	pub fn from_bytes(bytes: &[u8]) -> Result<Self, BufError> {
		let file = memfd()?;
		file.write_all_at(bytes, 0)?;
		Ok(Self::new_static(file, bytes.len() as u64))
	}
}
impl<T: Bufferable> Buf<T> {
	pub fn new(value: &T) -> Result<Self, WriteError> {
		let file = memfd()?;
		let len = encode_into(&file, 0, value)?;
		Ok(Self::new_static(file, len))
	}
	pub fn decode(&self) -> Result<T, ReadError> {
		T::read(&mut DataReader::from_bytes(self.bytes()?))
	}
	/// decodes over `out` with [`Convertable::read_into`], keeping `scratch` around between
	/// calls so rereading doesn't allocate once it settles
	pub fn decode_into(&self, out: &mut T, scratch: &mut Vec<u8>) -> Result<(), ReadError> {
		self.bytes_into(scratch)?;
		let mut data = DataReader::from_bytes(std::mem::take(scratch));
		let res = out.read_into(&mut data);
		*scratch = data.into_bytes();
		res
	}
	/// [`Buf::decode`] if there's anything new since the last call. cheap enough to call every
	/// frame, and a static one is only ever new once
	///
	/// if the sender is busy writing this says there's nothing new, so ask again later.
	/// contents that fail to decode only give an error once
	pub fn decode_if_changed(&mut self) -> Result<Option<T>, ReadError> {
		self.if_changed(T::read)
	}
	/// [`Buf::decode_if_changed`] over `out`, so it doesn't allocate once it settles. says if
	/// there was anything new
	///
	/// an error can leave `out` partly overwritten
	pub fn update(&mut self, out: &mut T) -> Result<bool, ReadError> {
		Ok(self.if_changed(|data| out.read_into(data))?.is_some())
	}
	fn if_changed<R>(
		&mut self,
		decode: impl FnOnce(&mut DataReader) -> Result<R, ReadError>,
	) -> Result<Option<R>, ReadError> {
		let mut bytes = match &mut self.kind {
			Kind::Live { scratch, .. } => std::mem::take(scratch),
			Kind::Static { .. } => Vec::new(),
		};
		let changed = self.update_bytes(&mut bytes);
		let mut data = DataReader::from_bytes(bytes);
		let res = match changed {
			Ok(true) => decode(&mut data).map(Some),
			Ok(false) => Ok(None),
			Err(e) => Err(e.into()),
		};
		if let Kind::Live { scratch, .. } = &mut self.kind {
			*scratch = data.into_bytes();
		}
		res
	}
}
impl<T> std::fmt::Debug for Buf<T> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		#[expect(deprecated)]
		f.debug_struct("Buf")
			.field("fd", &self.file.as_fd())
			.field("live", &self.is_live())
			.finish()
	}
}
/// a live one's file has a header before the contents, [`Buf::copy_to`] is the way to get just those
impl<T> AsFd for Buf<T> {
	fn as_fd(&self) -> BorrowedFd<'_> {
		self.file.as_fd()
	}
}
impl<T: 'static> Convertable for Buf<T> {
	fn write(&self, data: &mut impl Sink) -> Result<(), WriteError> {
		self.kind.write(data)?;
		data.write_fd(self.file.as_fd())
	}
	fn write_owned(self, data: &mut impl Sink) -> Result<(), WriteError> {
		self.kind.write(data)?;
		data.write_owned_fd(self.file.into())
	}
	fn read(data: &mut DataReader) -> Result<Self, ReadError> {
		match data.read_u8()? {
			STATIC_TAG => {
				let len = data.read_u64()?;
				Ok(Self::from_fd(data.read_fd()?, len)?)
			}
			LIVE_TAG => Ok(Self::new_live(data.read_fd()?.into())?),
			tag => Err(ReadError::UnknownEnumVariant(tag.into())),
		}
	}

	fn encoded_len(&self) -> usize {
		match self.kind {
			Kind::Static { .. } => size_of::<u8>() + size_of::<u64>(),
			Kind::Live { .. } => size_of::<u8>(),
		}
	}
}
impl Kind {
	fn write(&self, data: &mut impl Sink) -> Result<(), WriteError> {
		match self {
			Kind::Static { len, .. } => {
				data.write_u8(STATIC_TAG)?;
				data.write_u64(*len)
			}
			Kind::Live { .. } => data.write_u8(LIVE_TAG),
		}
	}
}

/// the start of a live buf's file, contents come right after
///
/// the generation goes up once before a write and once after, so it's odd while the contents
/// can't be trusted. a reader that sees the same even one before and after copying them knows
/// nothing changed in between
struct Header {
	generation: u64,
	len: u64,
}
impl Header {
	const SIZE: u64 = 16;
	const LEN_AT: u64 = 8;

	fn read(file: &File) -> Result<Self, BufError> {
		let mut b = [0; Self::SIZE as usize];
		file.read_exact_at(&mut b, 0).map_err(eof_is_short)?;
		let (generation, len) = b.split_at(Self::LEN_AT as usize);
		Ok(Self {
			generation: u64::from_le_bytes(generation.try_into().unwrap()),
			len: u64::from_le_bytes(len.try_into().unwrap()),
		})
	}
	fn is_mid_write(generation: u64) -> bool {
		generation % 2 == 1
	}
}

const SNAPSHOT_TRIES: usize = 8;

/// copies out a live buf's contents and says which generation they are
fn snapshot(file: &File, out: &mut Vec<u8>) -> Result<u64, BufError> {
	for _ in 0..SNAPSHOT_TRIES {
		let Header { generation, len } = Header::read(file)?;
		if !Header::is_mid_write(generation) {
			fence(Ordering::SeqCst);
			// a made up length shouldn't get to allocate whatever it wants
			let res = if (fstat(file)?.st_size as u64).saturating_sub(Header::SIZE) < len {
				Err(BufError::TooShort)
			} else {
				read_into(file, Header::SIZE, len, out)
			};
			fence(Ordering::SeqCst);
			if Header::read(file)?.generation == generation {
				return res.map(|_| generation);
			}
		}
		std::thread::yield_now();
	}
	Err(BufError::Busy)
}

fn read_into(file: &File, at: u64, len: u64, out: &mut Vec<u8>) -> Result<(), BufError> {
	let size = usize::try_from(len).map_err(|_| BufError::TooLarge(len))?;
	out.clear();
	out.try_reserve_exact(size)
		.map_err(|_| BufError::TooLarge(len))?;
	out.resize(size, 0);
	file.read_exact_at(out, at).map_err(eof_is_short)
}

/// the sender's side of a live [`Buf`], one memfd reused for every update
///
/// share it once and everyone who has it sees every update, no message needed. dropping this
/// just means it never changes again
///
/// whoever you share it with gets a writable fd since memfds can't be handed out read only,
/// so a peer could scribble over what other peers read
pub struct BufWriter<T = Raw> {
	file: File,
	generation: u64,
	len: u64,
	_t: PhantomData<fn() -> T>,
}
impl<T> BufWriter<T> {
	pub fn new() -> Result<Self, BufError> {
		let file = memfd()?;
		file.set_len(Header::SIZE)?;
		Ok(Self {
			file,
			generation: 0,
			len: 0,
			_t: PhantomData,
		})
	}
	pub fn len(&self) -> u64 {
		self.len
	}
	pub fn is_empty(&self) -> bool {
		self.len == 0
	}
	#[deprecated(
		since = "0.3.1",
		note = "Live buffers have many Design issues, please use static buffers with an explicit update method call instead."
	)]
	pub fn share(&self) -> Result<Buf<T>, BufError> {
		Buf::new_live(self.file.try_clone()?)
	}
	/// `write` puts the contents after the header and gives back their length
	///
	/// if it fails the generation stays odd, so nobody reads the mess until a later one works
	fn rewrite<E: From<BufError>>(
		&mut self,
		write: impl FnOnce(&File) -> Result<u64, E>,
	) -> Result<(), E> {
		self.generation |= 1;
		self.put(0, self.generation)?;
		fence(Ordering::SeqCst);
		self.len = write(&self.file)?;
		self.put(Header::LEN_AT, self.len)?;
		self.file
			.set_len(Header::SIZE + self.len)
			.map_err(BufError::from)?;
		fence(Ordering::SeqCst);
		self.put(0, self.generation + 1)?;
		self.generation += 1;
		Ok(())
	}
	fn put(&self, at: u64, v: u64) -> Result<(), BufError> {
		Ok(self.file.write_all_at(&v.to_le_bytes(), at)?)
	}
}
impl BufWriter<Raw> {
	pub fn set_bytes(&mut self, bytes: &[u8]) -> Result<(), BufError> {
		self.rewrite(|file| {
			file.write_all_at(bytes, Header::SIZE)?;
			Ok(bytes.len() as u64)
		})
	}
}
impl<T: Bufferable> BufWriter<T> {
	/// if this fails everyone keeps what they last read until one that works
	pub fn set(&mut self, value: &T) -> Result<(), WriteError> {
		self.rewrite(|file| encode_into(file, Header::SIZE, value))
	}
}

fn check(file: &File, len: u64) -> Result<(), BufError> {
	let stat = fstat(file)?;
	if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
		return Err(BufError::NotAFile);
	}
	let flags = fcntl_getfl(file)?;
	if flags.contains(OFlags::PATH) || flags.intersection(OFlags::RWMODE) == OFlags::WRONLY {
		return Err(BufError::NotReadable);
	}
	if (stat.st_size as u64) < len {
		return Err(BufError::TooShort);
	}
	Ok(())
}

fn encode_into(file: &File, start: u64, value: &impl Convertable) -> Result<u64, WriteError> {
	let mut w = Chunked {
		file,
		chunk: [0; CHUNK],
		used: 0,
		at: start,
	};
	value.write(&mut w)?;
	w.flush()?;
	Ok(w.at - start)
}

/// past 32k bigger chunks stop paying for the stack they take
const CHUNK: usize = 32 * 1024;

/// encodes into a file through a chunk on the stack, so even a huge value never needs a
/// copy of itself in memory. a write too big for the chunk goes straight to the file
struct Chunked<'a> {
	file: &'a File,
	chunk: [u8; CHUNK],
	used: usize,
	at: u64,
}
impl Chunked<'_> {
	fn put(&mut self, bytes: &[u8]) -> Result<(), BufError> {
		self.file.write_all_at(bytes, self.at)?;
		self.at += bytes.len() as u64;
		Ok(())
	}
	fn flush(&mut self) -> Result<(), BufError> {
		self.file.write_all_at(&self.chunk[..self.used], self.at)?;
		self.at += self.used as u64;
		self.used = 0;
		Ok(())
	}
}
impl Sink for Chunked<'_> {
	#[inline]
	fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), WriteError> {
		if bytes.len() > CHUNK - self.used {
			self.flush()?;
			if bytes.len() > CHUNK {
				return Ok(self.put(bytes)?);
			}
		}
		self.chunk[self.used..self.used + bytes.len()].copy_from_slice(bytes);
		self.used += bytes.len();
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

fn memfd() -> Result<File, BufError> {
	Ok(File::from(memfd_create("gluon-buf", MemfdFlags::CLOEXEC)?))
}

fn eof_is_short(e: io::Error) -> BufError {
	match e.kind() {
		ErrorKind::UnexpectedEof => BufError::TooShort,
		_ => e.into(),
	}
}

#[derive(Debug, Error)]
pub enum BufError {
	#[error("Buf fd is not a regular file")]
	NotAFile,
	#[error("Buf fd is not open for reading")]
	NotReadable,
	#[error("Buf file is shorter than its length")]
	TooShort,
	#[error("Buf of {0} bytes is too large to read into memory")]
	TooLarge(u64),
	#[error("Buf kept changing while it was being read")]
	Busy,
	#[error("Buf io failed: {0}")]
	Io(#[from] io::Error),
}
impl From<Errno> for BufError {
	fn from(e: Errno) -> Self {
		Self::Io(e.into())
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{DataBuilder, FdVec};
	use std::fs::OpenOptions;

	fn send<T: 'static>(buf: &Buf<T>) -> Result<Buf<T>, ReadError> {
		let mut data = DataBuilder::new();
		buf.write(&mut data).unwrap();
		let fds: FdVec = [buf.as_fd().try_clone_to_owned().unwrap()]
			.into_iter()
			.collect();
		let msg = data.finish(8);
		let (_, mut reader) = DataReader::from_wire(msg.data(), fds)?;
		Buf::read(&mut reader)
	}

	fn tmp(name: &str) -> (std::path::PathBuf, File) {
		let path = std::env::temp_dir().join(format!("gluon-buf-{}-{name}", std::process::id()));
		let file = OpenOptions::new()
			.read(true)
			.write(true)
			.create(true)
			.truncate(true)
			.open(&path)
			.unwrap();
		(path, file)
	}

	#[test]
	fn round_trip() {
		let v = vec![vec![1.0f32, 2.0], vec![], vec![3.5; 4000]];
		let buf = send(&Buf::new(&v).unwrap()).unwrap();
		assert!(buf.len().unwrap() > crate::MAX_MESSAGE_SIZE as u64);
		assert_eq!(buf.decode().unwrap(), v);
	}

	#[test]
	fn raw_round_trip() {
		let buf = send(&Buf::from_bytes(b"hello").unwrap()).unwrap();
		assert_eq!(buf.bytes().unwrap(), b"hello");
	}

	#[test]
	fn decode_into_reuses_scratch() {
		let buf = Buf::new(&vec![String::from("hi"); 64]).unwrap();
		let (mut out, mut scratch) = (Vec::new(), Vec::new());
		buf.decode_into(&mut out, &mut scratch).unwrap();
		let ptr = scratch.as_ptr();
		buf.decode_into(&mut out, &mut scratch).unwrap();
		assert_eq!(scratch.as_ptr(), ptr);
		assert_eq!(out, vec![String::from("hi"); 64]);
	}

	#[test]
	fn pipe_is_not_a_file() {
		let (r, _w) = std::io::pipe().unwrap();
		assert!(matches!(Buf::<Raw>::from_fd(r, 0), Err(BufError::NotAFile)));
	}

	#[test]
	fn write_only_is_not_readable() {
		let (path, _) = tmp("wronly");
		let file = OpenOptions::new().write(true).open(&path).unwrap();
		let _ = std::fs::remove_file(&path);
		assert!(matches!(
			Buf::<Raw>::from_fd(file, 0),
			Err(BufError::NotReadable)
		));
	}

	#[test]
	fn short_file_is_refused() {
		let buf = Buf::from_bytes(b"abc").unwrap();
		let fd = buf.as_fd().try_clone_to_owned().unwrap();
		assert!(matches!(
			Buf::<Raw>::from_fd(fd, 4),
			Err(BufError::TooShort)
		));
	}

	#[test]
	fn truncated_after_receive() {
		let sent = Buf::from_bytes(&[7; 100]).unwrap();
		let got = send(&sent).unwrap();
		sent.file.set_len(10).unwrap();
		assert!(matches!(got.bytes(), Err(BufError::TooShort)));
	}

	#[test]
	#[expect(deprecated)]
	fn static_is_new_once() {
		let mut got = send(&Buf::new(&vec![1u32, 2]).unwrap()).unwrap();
		assert!(!got.is_live());
		let mut out = Vec::new();
		assert!(got.update(&mut out).unwrap());
		assert_eq!(out, [1, 2]);
		assert!(!got.update(&mut out).unwrap());
		assert_eq!(got.decode().unwrap(), [1, 2]);
	}

	#[test]
	#[expect(deprecated)]
	fn live_updates_without_a_message() {
		let mut w = BufWriter::new().unwrap();
		let mut got = send(&w.share().unwrap()).unwrap();
		assert!(got.is_live());
		let mut out = vec![String::from("old")];
		assert!(!got.update(&mut out).unwrap(), "nothing was written yet");
		assert_eq!(out, ["old"]);

		for n in [3, 5000, 0, 1] {
			let v = vec![String::from("a"); n];
			w.set(&v).unwrap();
			assert!(got.update(&mut out).unwrap());
			assert_eq!(out, v);
			assert!(!got.update(&mut out).unwrap(), "nothing changed since");
			assert_eq!(got.len().unwrap(), w.len());
			assert_eq!(
				fstat(&w.file).unwrap().st_size as u64,
				Header::SIZE + w.len()
			);
		}

		w.set(&vec![String::from("skipped")]).unwrap();
		w.set(&vec![String::from("latest")]).unwrap();
		drop(w);
		assert!(got.update(&mut out).unwrap());
		assert_eq!(out, ["latest"]);
		assert!(!got.update(&mut out).unwrap());
	}

	#[test]
	#[expect(deprecated)]
	fn decode_if_changed_only_gives_new_values() {
		let mut w = BufWriter::new().unwrap();
		let mut live = send(&w.share().unwrap()).unwrap();
		assert_eq!(live.decode_if_changed().unwrap(), None);
		for v in [vec![1u32, 2], vec![], vec![3]] {
			w.set(&v).unwrap();
			assert_eq!(live.decode_if_changed().unwrap(), Some(v));
			assert_eq!(live.decode_if_changed().unwrap(), None);
		}

		let mut fixed = send(&Buf::new(&vec![4u32]).unwrap()).unwrap();
		assert_eq!(fixed.decode_if_changed().unwrap(), Some(vec![4]));
		assert_eq!(fixed.decode_if_changed().unwrap(), None);
	}

	#[test]
	#[expect(deprecated)]
	fn mid_write_keeps_the_old_contents() {
		let mut w = BufWriter::new().unwrap();
		w.set(&vec![1u32]).unwrap();
		let mut got = send(&w.share().unwrap()).unwrap();
		let mut out = Vec::new();
		assert!(got.update(&mut out).unwrap());

		let failed = w.rewrite(|file| {
			file.write_all_at(&[0xff; 64], Header::SIZE)?;
			Err(BufError::TooShort)
		});
		assert!(failed.is_err());
		assert!(!got.update(&mut out).unwrap());
		assert_eq!(out, [1]);
		assert!(matches!(got.bytes(), Err(BufError::Busy)));

		w.set(&vec![2]).unwrap();
		assert!(got.update(&mut out).unwrap());
		assert_eq!(out, [2]);
	}

	#[test]
	#[expect(deprecated)]
	fn bad_contents_only_fail_once() {
		let mut w = BufWriter::<Vec<String>>::new().unwrap();
		let mut got = send(&w.share().unwrap()).unwrap();
		let mut out = Vec::new();

		w.rewrite(|file| {
			file.write_all_at(&[0xff; 4], Header::SIZE)?;
			Ok::<_, BufError>(4)
		})
		.unwrap();
		assert!(got.update(&mut out).is_err());
		assert!(!got.update(&mut out).unwrap());

		w.set(&vec![]).unwrap();
		w.put(Header::LEN_AT, 1 << 60).unwrap();
		assert!(matches!(
			got.update(&mut out),
			Err(ReadError::Buf(BufError::TooShort))
		));
		assert!(!got.update(&mut out).unwrap());
	}

	#[test]
	fn live_needs_a_header() {
		let mut data = DataBuilder::new();
		data.write_u8(LIVE_TAG).unwrap();
		let fds: FdVec = [memfd().unwrap().into()].into_iter().collect();
		let (_, mut reader) = DataReader::from_wire(data.finish(8).data(), fds).unwrap();
		assert!(matches!(
			Buf::<Raw>::read(&mut reader),
			Err(ReadError::Buf(BufError::TooShort))
		));
	}

	/// every write is one number repeated that many times, so any mix of two shows
	#[test]
	#[expect(deprecated)]
	fn racing_reads_are_never_torn() {
		let mut w = BufWriter::new().unwrap();
		let mut got = send(&w.share().unwrap()).unwrap();
		let writer = std::thread::spawn(move || {
			for i in 0..4_000u32 {
				let n = i.wrapping_mul(7919) % 20_000;
				w.set(&vec![n; n as usize]).unwrap();
				if i % 4 == 0 {
					std::thread::sleep(std::time::Duration::from_micros(50));
				}
			}
			w.set(&vec![5; 5]).unwrap();
		});
		let (mut out, mut reads) = (Vec::new(), 0);
		loop {
			let done = writer.is_finished();
			if got.update(&mut out).unwrap() {
				reads += 1;
				let n = out.len() as u32;
				assert!(out.iter().all(|v| *v == n), "torn read of {n}");
			}
			if done {
				break;
			}
		}
		writer.join().unwrap();
		assert!(reads > 100, "only {reads} reads raced, this proves nothing");
		assert_eq!(out, [5; 5]);
	}

	#[test]
	#[expect(deprecated)]
	fn writer_raw() {
		let mut w = BufWriter::new().unwrap();
		w.set_bytes(b"hello world").unwrap();
		w.set_bytes(b"bye").unwrap();
		let mut got = w.share().unwrap();
		assert_eq!(got.bytes().unwrap(), b"bye");
		let mut out = Vec::new();
		assert!(got.update_bytes(&mut out).unwrap());
		assert_eq!(out, b"bye");
	}

	#[test]
	fn chunk_boundaries() {
		let big = String::from_utf8(vec![b'x'; CHUNK * 3 + 7]).unwrap();
		let cases = [
			vec![],
			vec![String::from("small")],
			vec![String::from_utf8(vec![b'y'; CHUNK - 8]).unwrap()],
			vec![String::from_utf8(vec![b'y'; CHUNK - 4]).unwrap(); 3],
			vec![String::from("before"), big.clone(), String::from("after")],
			vec![String::from("z"); CHUNK],
		];
		for v in cases {
			let buf = send(&Buf::new(&v).unwrap()).unwrap();
			assert_eq!(buf.len().unwrap() as usize, v.encoded_len());
			assert_eq!(buf.decode().unwrap(), v);
		}
	}

	#[test]
	#[expect(deprecated)]
	fn writer_set_over_chunks() {
		let mut w = BufWriter::new().unwrap();
		let big = vec![String::from("big"); CHUNK];
		w.set(&big).unwrap();
		let got = send(&w.share().unwrap()).unwrap();
		assert_eq!(got.decode().unwrap(), big);
		w.set(&vec![String::from("small")]).unwrap();
		assert_eq!(got.decode().unwrap(), vec![String::from("small")]);
	}

	#[test]
	fn copy_to_disk() {
		let (path, file) = tmp("copy");
		let buf = Buf::from_bytes(&[42; 20000]).unwrap();
		buf.copy_to(&file).unwrap();
		let _ = std::fs::remove_file(&path);
		let mut out = vec![0; 20000];
		file.read_exact_at(&mut out, 0).unwrap();
		assert_eq!(out, vec![42; 20000]);
	}

	#[test]
	#[expect(deprecated)]
	fn copy_live_leaves_out_the_header() {
		let (path, file) = tmp("copy-live");
		let mut w = BufWriter::new().unwrap();
		w.set_bytes(&[42; 20000]).unwrap();
		w.share().unwrap().copy_to(&file).unwrap();
		assert_eq!(std::fs::read(&path).unwrap(), vec![42; 20000]);
		let _ = std::fs::remove_file(&path);
	}
}
