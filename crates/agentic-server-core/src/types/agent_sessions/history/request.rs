//! The recorded store endpoint also accepts null, an empty string, or an empty array as an empty request.

use super::HistoryStoreParams;
use serde::de::{self, IgnoredAny, MapAccess, SeqAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer};
use std::fmt;

pub struct HistoryStoreRequest(pub HistoryStoreParams);

impl<'de> Deserialize<'de> for HistoryStoreRequest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(StoreVisitor)
    }
}

struct StoreVisitor;
impl<'de> Visitor<'de> for StoreVisitor {
    type Value = HistoryStoreRequest;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an object")
    }
    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(HistoryStoreRequest(HistoryStoreParams::default()))
    }
    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        if value.is_empty() {
            self.visit_unit()
        } else {
            Err(E::invalid_type(de::Unexpected::Str(value), &self))
        }
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        if seq.next_element::<IgnoredAny>()?.is_none() {
            self.visit_unit()
        } else {
            Err(de::Error::invalid_type(de::Unexpected::Seq, &self))
        }
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        HistoryStoreParams::deserialize(MapAccessDeserializer::new(map)).map(HistoryStoreRequest)
    }
}
