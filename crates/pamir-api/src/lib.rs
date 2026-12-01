//! Pamir's gRPC API, generated from the schema under `proto/`.

/// The `pamir.v1` package.
#[expect(
    clippy::allow_attributes_without_reason,
    reason = "tonic's generated code allows lints without one"
)]
pub mod v1 {
    tonic::include_proto!("pamir.v1");
}

/// The schema's descriptors, which gRPC reflection is answered from.
pub const FILE_DESCRIPTOR_SET: &[u8] = tonic::include_file_descriptor_set!("pamir_descriptor");

#[cfg(test)]
mod tests {
    use prost::{DecodeError, Message};
    use prost_types::FileDescriptorSet;

    use super::FILE_DESCRIPTOR_SET;

    /// The descriptors reflection is answered from describe each service
    /// of the schema.
    #[test]
    fn descriptor_set_names_each_service() -> Result<(), DecodeError> {
        let set = FileDescriptorSet::decode(FILE_DESCRIPTOR_SET)?;
        let services: Vec<String> = set
            .file
            .iter()
            .flat_map(|file| {
                file.service
                    .iter()
                    .map(move |service| format!("{}.{}", file.package(), service.name()))
            })
            .collect();
        assert_eq!(services, ["pamir.v1.PlaceholderService"]);
        Ok(())
    }
}
