//! A path serializes as its source text and its variables, and deserializes by compiling them again, so a plan
//! read from outside passes the same checks as a query. Slot numbers are never serialized.

use serde::de::Error;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::ir::JsonPath;

#[derive(Serialize, Deserialize)]
struct Stored<'a> {
    #[serde(borrow)]
    source: std::borrow::Cow<'a, str>,
    variables: Vec<std::borrow::Cow<'a, str>>,
}

impl Serialize for JsonPath {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        Stored {
            source: self.source().into(),
            variables: self.variables().iter().map(|v| (&**v).into()).collect(),
        }
        .serialize(s)
    }
}

impl<'de> Deserialize<'de> for JsonPath {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let stored = Stored::deserialize(d)?;
        let names: Vec<&str> = stored.variables.iter().map(|v| &**v).collect();
        super::compile(&stored.source, &names).map_err(D::Error::custom)
    }
}
