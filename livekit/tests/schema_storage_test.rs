// Copyright 2026 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#[cfg(feature = "__lk-e2e-test")]
use {
    anyhow::{Ok, Result},
    common::{test_rooms, test_rooms_with_options, TestRoomOptions},
    livekit::data_track::{DataTrackSchemaEncoding, DataTrackSchemaId},
    livekit_token::VideoGrants,
    test_case::test_case,
};

mod common;

const MAX_SCHEMA_DEFINITION_SIZE: usize = 60_000;

/// Options for a participant that defines schemas.
///
/// The server stores a schema as a data blob, and since v1.14.0 storing a data blob
/// requires the `canUpdateOwnMetadata` grant.
#[cfg(feature = "__lk-e2e-test")]
fn schema_writer() -> TestRoomOptions {
    VideoGrants { room_join: true, can_update_own_metadata: Some(true), ..Default::default() }
        .into()
}

#[cfg(feature = "__lk-e2e-test")]
#[test_case(DataTrackSchemaEncoding::JsonSchema ; "json_schema")]
#[test_case(DataTrackSchemaEncoding::Protobuf ; "protobuf")]
#[test_case(DataTrackSchemaEncoding::Custom("a".to_string()) ; "custom")]
#[test_log::test(tokio::test)]
async fn test_define_schema(encoding: DataTrackSchemaEncoding) -> Result<()> {
    let mut rooms = test_rooms_with_options([TestRoomOptions::default(), schema_writer()]).await?;
    let (pub_room, _) = rooms.pop().unwrap();
    let (sub_room, _) = rooms.pop().unwrap();
    let identity = pub_room.local_participant().identity();

    let id = DataTrackSchemaId::new("some_schema", encoding);
    let definition = "a".repeat(MAX_SCHEMA_DEFINITION_SIZE);

    pub_room.local_participant().define_schema(id.clone(), definition.clone()).await?;

    let retrieved = sub_room.local_participant().get_schema(id, identity).await?;
    assert_eq!(retrieved, definition);

    Ok(())
}

#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_define_schema_over_limit() -> Result<()> {
    let (room, _) = test_rooms_with_options([schema_writer()]).await?.pop().unwrap();

    let id = DataTrackSchemaId::new("some_schema", DataTrackSchemaEncoding::JsonSchema);
    let definition = "a".repeat(2 * MAX_SCHEMA_DEFINITION_SIZE); // Deliberately over size limit

    let result = room.local_participant().define_schema(id, definition).await;
    assert!(result.is_err());

    Ok(())
}

#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_define_schema_replace() -> Result<()> {
    let mut rooms = test_rooms_with_options([TestRoomOptions::default(), schema_writer()]).await?;
    let (pub_room, _) = rooms.pop().unwrap();
    let (sub_room, _) = rooms.pop().unwrap();
    let identity = pub_room.local_participant().identity();

    let id = DataTrackSchemaId::new("some_schema", DataTrackSchemaEncoding::JsonSchema);
    let initial = "a".repeat(MAX_SCHEMA_DEFINITION_SIZE);
    let updated = "b".repeat(MAX_SCHEMA_DEFINITION_SIZE);

    pub_room.local_participant().define_schema(id.clone(), initial).await?;
    pub_room.local_participant().define_schema(id.clone(), updated.clone()).await?;

    let retrieved = sub_room.local_participant().get_schema(id, identity).await?;
    assert_eq!(retrieved, updated);

    Ok(())
}

#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_define_schema_unauthorized() -> Result<()> {
    let (room, _) = test_rooms(1).await?.pop().unwrap();

    let id = DataTrackSchemaId::new("some_schema", DataTrackSchemaEncoding::JsonSchema);
    let definition = "a".repeat(MAX_SCHEMA_DEFINITION_SIZE);

    let result = room.local_participant().define_schema(id, definition).await;
    assert!(result.is_err());

    Ok(())
}

#[cfg(feature = "__lk-e2e-test")]
#[test_log::test(tokio::test)]
async fn test_get_undefined_schema() -> Result<()> {
    let (room, _) = test_rooms(1).await?.pop().unwrap();
    let identity = room.local_participant().identity();

    let id = DataTrackSchemaId::new("undefined", DataTrackSchemaEncoding::JsonSchema);
    let result = room.local_participant().get_schema(id, identity).await;
    assert!(result.is_err());

    Ok(())
}
