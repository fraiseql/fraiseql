//! A `serde::Serializer` that writes nothing and records, for every map it is handed, the
//! map's path in the serialised value and its keys in the order they arrive.
//!
//! A struct and a map are both a JSON object, so the written JSON cannot say which object
//! was a map; this sees the `serialize_map` call itself. A struct with a
//! `#[serde(flatten)]` field is serialised through `serialize_map` too, with no length
//! (serde cannot know how many keys the flattened part adds): it is recorded as a
//! flattened struct, not a map, and its fields are walked like any struct's. A map with a
//! length is a map: a `BTreeMap`, `HashMap`, `IndexMap` or a JSON object.
//!
//! Limit: a map inside a `#[serde(flatten)]` field writes its entries straight into the
//! enclosing struct's `serialize_map` call, so its keys are recorded as that flattened
//! struct's and their order is not checked here. `tools/check-serialized-maps.py` reads
//! that field's type, so a hashed map there fails it instead.

use std::fmt;

use serde::{
    Serialize, Serializer,
    ser::{self, Impossible},
};

/// One `serialize_map` call: where it was, and its keys in arrival order.
pub struct RecordedMap {
    /// `/`-separated: struct field names, map keys and sequence indices.
    pub path: String,
    pub keys: Vec<String>,
}

/// What [`record`] saw.
#[derive(Default)]
pub struct Probe {
    path:          Vec<String>,
    /// Every map, in the order serialisation reached it.
    pub maps:      Vec<RecordedMap>,
    /// The path of every struct serialised as a map because a field is flattened.
    pub flattened: Vec<String>,
}

/// Serialise `value` through the probe.
///
/// # Panics
///
/// When `value` fails to serialise, or a map has a key that is not a string, an integer,
/// a `char` or a unit enum variant.
#[must_use]
pub fn record<T: Serialize>(value: &T) -> Probe {
    let mut probe = Probe::default();
    value.serialize(&mut probe).unwrap();
    probe
}

impl Probe {
    fn here(&self) -> String {
        format!("/{}", self.path.join("/"))
    }

    fn nested<T: Serialize + ?Sized>(&mut self, segment: String, value: &T) -> Result<(), Error> {
        self.path.push(segment);
        let result = value.serialize(&mut *self);
        self.path.pop();
        result
    }
}

#[derive(Debug)]
pub struct Error(String);

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

impl ser::Error for Error {
    fn custom<M: fmt::Display>(message: M) -> Self {
        Self(message.to_string())
    }
}

/// The open map or struct-with-a-flattened-field: its keys so far and the key whose value
/// comes next.
pub struct MapRecorder<'p> {
    probe:   &'p mut Probe,
    /// A map (`serialize_map` had a length), not a struct with a flattened field.
    is_map:  bool,
    keys:    Vec<String>,
    pending: Option<String>,
}

/// An open sequence, tuple or struct: the index of the next element.
pub struct Compound<'p> {
    probe: &'p mut Probe,
    index: usize,
}

impl<'p> Serializer for &'p mut Probe {
    type Error = Error;
    type Ok = ();
    type SerializeMap = MapRecorder<'p>;
    type SerializeSeq = Compound<'p>;
    type SerializeStruct = Compound<'p>;
    type SerializeStructVariant = Compound<'p>;
    type SerializeTuple = Compound<'p>;
    type SerializeTupleStruct = Compound<'p>;
    type SerializeTupleVariant = Compound<'p>;

    fn serialize_bool(self, _: bool) -> Result<(), Error> {
        Ok(())
    }

    fn serialize_i8(self, _: i8) -> Result<(), Error> {
        Ok(())
    }

    fn serialize_i16(self, _: i16) -> Result<(), Error> {
        Ok(())
    }

    fn serialize_i32(self, _: i32) -> Result<(), Error> {
        Ok(())
    }

    fn serialize_i64(self, _: i64) -> Result<(), Error> {
        Ok(())
    }

    fn serialize_u8(self, _: u8) -> Result<(), Error> {
        Ok(())
    }

    fn serialize_u16(self, _: u16) -> Result<(), Error> {
        Ok(())
    }

    fn serialize_u32(self, _: u32) -> Result<(), Error> {
        Ok(())
    }

    fn serialize_u64(self, _: u64) -> Result<(), Error> {
        Ok(())
    }

    fn serialize_f32(self, _: f32) -> Result<(), Error> {
        Ok(())
    }

    fn serialize_f64(self, _: f64) -> Result<(), Error> {
        Ok(())
    }

    fn serialize_char(self, _: char) -> Result<(), Error> {
        Ok(())
    }

    fn serialize_str(self, _: &str) -> Result<(), Error> {
        Ok(())
    }

    fn serialize_bytes(self, _: &[u8]) -> Result<(), Error> {
        Ok(())
    }

    fn serialize_none(self) -> Result<(), Error> {
        Ok(())
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<(), Error> {
        value.serialize(self)
    }

    fn serialize_unit(self) -> Result<(), Error> {
        Ok(())
    }

    fn serialize_unit_struct(self, _: &'static str) -> Result<(), Error> {
        Ok(())
    }

    fn serialize_unit_variant(self, _: &'static str, _: u32, _: &'static str) -> Result<(), Error> {
        Ok(())
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        self.nested(variant.to_string(), value)
    }

    fn serialize_seq(self, _: Option<usize>) -> Result<Compound<'p>, Error> {
        Ok(Compound {
            probe: self,
            index: 0,
        })
    }

    fn serialize_tuple(self, _: usize) -> Result<Compound<'p>, Error> {
        Ok(Compound {
            probe: self,
            index: 0,
        })
    }

    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Compound<'p>, Error> {
        Ok(Compound {
            probe: self,
            index: 0,
        })
    }

    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Compound<'p>, Error> {
        Ok(Compound {
            probe: self,
            index: 0,
        })
    }

    fn serialize_map(self, len: Option<usize>) -> Result<MapRecorder<'p>, Error> {
        Ok(MapRecorder {
            probe:   self,
            is_map:  len.is_some(),
            keys:    Vec::new(),
            pending: None,
        })
    }

    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Compound<'p>, Error> {
        Ok(Compound {
            probe: self,
            index: 0,
        })
    }

    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Compound<'p>, Error> {
        Ok(Compound {
            probe: self,
            index: 0,
        })
    }
}

impl ser::SerializeMap for MapRecorder<'_> {
    type Error = Error;
    type Ok = ();

    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<(), Error> {
        let key = key.serialize(KeyName)?;
        self.keys.push(key.clone());
        self.pending = Some(key);
        Ok(())
    }

    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        let key = self.pending.take().ok_or_else(|| Error("a map value with no key".into()))?;
        self.probe.nested(key, value)
    }

    fn end(self) -> Result<(), Error> {
        let path = self.probe.here();
        if self.is_map {
            self.probe.maps.push(RecordedMap {
                path,
                keys: self.keys,
            });
        } else {
            self.probe.flattened.push(path);
        }
        Ok(())
    }
}

impl Compound<'_> {
    fn element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        let index = self.index;
        self.index += 1;
        self.probe.nested(index.to_string(), value)
    }
}

impl ser::SerializeSeq for Compound<'_> {
    type Error = Error;
    type Ok = ();

    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        self.element(value)
    }

    fn end(self) -> Result<(), Error> {
        Ok(())
    }
}

impl ser::SerializeTuple for Compound<'_> {
    type Error = Error;
    type Ok = ();

    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        self.element(value)
    }

    fn end(self) -> Result<(), Error> {
        Ok(())
    }
}

impl ser::SerializeTupleStruct for Compound<'_> {
    type Error = Error;
    type Ok = ();

    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        self.element(value)
    }

    fn end(self) -> Result<(), Error> {
        Ok(())
    }
}

impl ser::SerializeTupleVariant for Compound<'_> {
    type Error = Error;
    type Ok = ();

    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<(), Error> {
        self.element(value)
    }

    fn end(self) -> Result<(), Error> {
        Ok(())
    }
}

impl ser::SerializeStruct for Compound<'_> {
    type Error = Error;
    type Ok = ();

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        name: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        self.probe.nested(name.to_string(), value)
    }

    fn end(self) -> Result<(), Error> {
        Ok(())
    }
}

impl ser::SerializeStructVariant for Compound<'_> {
    type Error = Error;
    type Ok = ();

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        name: &'static str,
        value: &T,
    ) -> Result<(), Error> {
        self.probe.nested(name.to_string(), value)
    }

    fn end(self) -> Result<(), Error> {
        Ok(())
    }
}

/// A map key as the text JSON writes it.
struct KeyName;

impl KeyName {
    fn refuse(kind: &str) -> Error {
        Error(format!("a map key that is {kind}, which JSON cannot write as a key"))
    }
}

impl Serializer for KeyName {
    type Error = Error;
    type Ok = String;
    type SerializeMap = Impossible<String, Error>;
    type SerializeSeq = Impossible<String, Error>;
    type SerializeStruct = Impossible<String, Error>;
    type SerializeStructVariant = Impossible<String, Error>;
    type SerializeTuple = Impossible<String, Error>;
    type SerializeTupleStruct = Impossible<String, Error>;
    type SerializeTupleVariant = Impossible<String, Error>;

    fn serialize_bool(self, _: bool) -> Result<String, Error> {
        Err(Self::refuse("a bool"))
    }

    fn serialize_i8(self, v: i8) -> Result<String, Error> {
        Ok(v.to_string())
    }

    fn serialize_i16(self, v: i16) -> Result<String, Error> {
        Ok(v.to_string())
    }

    fn serialize_i32(self, v: i32) -> Result<String, Error> {
        Ok(v.to_string())
    }

    fn serialize_i64(self, v: i64) -> Result<String, Error> {
        Ok(v.to_string())
    }

    fn serialize_u8(self, v: u8) -> Result<String, Error> {
        Ok(v.to_string())
    }

    fn serialize_u16(self, v: u16) -> Result<String, Error> {
        Ok(v.to_string())
    }

    fn serialize_u32(self, v: u32) -> Result<String, Error> {
        Ok(v.to_string())
    }

    fn serialize_u64(self, v: u64) -> Result<String, Error> {
        Ok(v.to_string())
    }

    fn serialize_f32(self, _: f32) -> Result<String, Error> {
        Err(Self::refuse("a float"))
    }

    fn serialize_f64(self, _: f64) -> Result<String, Error> {
        Err(Self::refuse("a float"))
    }

    fn serialize_char(self, v: char) -> Result<String, Error> {
        Ok(v.to_string())
    }

    fn serialize_str(self, v: &str) -> Result<String, Error> {
        Ok(v.to_string())
    }

    fn serialize_bytes(self, _: &[u8]) -> Result<String, Error> {
        Err(Self::refuse("bytes"))
    }

    fn serialize_none(self) -> Result<String, Error> {
        Err(Self::refuse("absent"))
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<String, Error> {
        value.serialize(self)
    }

    fn serialize_unit(self) -> Result<String, Error> {
        Err(Self::refuse("a unit"))
    }

    fn serialize_unit_struct(self, _: &'static str) -> Result<String, Error> {
        Err(Self::refuse("a unit struct"))
    }

    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        variant: &'static str,
    ) -> Result<String, Error> {
        Ok(variant.to_string())
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        value: &T,
    ) -> Result<String, Error> {
        value.serialize(self)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<String, Error> {
        Err(Self::refuse("an enum variant with data"))
    }

    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, Error> {
        Err(Self::refuse("a sequence"))
    }

    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, Error> {
        Err(Self::refuse("a tuple"))
    }

    fn serialize_tuple_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct, Error> {
        Err(Self::refuse("a tuple struct"))
    }

    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant, Error> {
        Err(Self::refuse("a tuple variant"))
    }

    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, Error> {
        Err(Self::refuse("a map"))
    }

    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Self::SerializeStruct, Error> {
        Err(Self::refuse("a struct"))
    }

    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant, Error> {
        Err(Self::refuse("a struct variant"))
    }
}
