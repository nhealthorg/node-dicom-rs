use dicom_core::{dicom_value, value::C, DataElement, DataDictionary, PrimitiveValue, Tag, VR};
use dicom_core::header::Header;
use dicom_encoding::transfer_syntax::TransferSyntaxIndex;
use dicom_dictionary_std::{tags, StandardDataDictionary};
use dicom_object::{mem::InMemDicomObject, StandardDataDictionary as StdDict};
use dicom_ul::association::client::{ClientAssociationOptions};
use dicom_ul::pdu::{PDataValue, PDataValueType, Pdu};
use napi::threadsafe_function::ThreadsafeFunctionCallMode;
use snafu::{ResultExt, Whatever};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Instant;

use super::{
    MoveArgs, MoveCallbacks, MoveCompletedData, MoveCompletedEvent, MoveResult,
    MoveScuError, MoveSubOperationData, MoveSubOperationEvent,
};

static NEXT_MOVE_MESSAGE_ID: AtomicU16 = AtomicU16::new(1);

/// Parse address in format "AE@host:port" or "host:port"
fn parse_address(addr: &str) -> Result<(Option<String>, String, u16), String> {
    // Check if address contains AE title
    let (ae_title, host_port) = if let Some((ae, rest)) = addr.split_once('@') {
        (Some(ae.to_string()), rest)
    } else {
        (None, addr)
    };

    // Parse host and port
    let (host, port) = host_port
        .rsplit_once(':')
        .ok_or_else(|| "Invalid address format: missing port".to_string())?;

    let port: u16 = port
        .parse()
        .map_err(|_| "Invalid port number".to_string())?;

    Ok((ae_title, host.to_string(), port))
}

/// Build a C-MOVE request command
fn move_req_command(
    abstract_syntax: &str,
    message_id: u16,
    move_destination: &str,
    priority: u16,
) -> InMemDicomObject<StdDict> {
    InMemDicomObject::command_from_element_iter([
        DataElement::new(
            tags::AFFECTED_SOP_CLASS_UID,
            VR::UI,
            dicom_value!(Str, abstract_syntax),
        ),
        DataElement::new(tags::COMMAND_FIELD, VR::US, dicom_value!(U16, [0x0021])),
        DataElement::new(tags::MESSAGE_ID, VR::US, dicom_value!(U16, [message_id])),
        DataElement::new(tags::PRIORITY, VR::US, dicom_value!(U16, [priority])),
        DataElement::new(
            tags::COMMAND_DATA_SET_TYPE,
            VR::US,
            dicom_value!(U16, [0x0001]),
        ),
        DataElement::new(
            tags::MOVE_DESTINATION,
            VR::AE,
            dicom_value!(Str, move_destination),
        ),
    ])
}

/// Build query object from HashMap
fn build_query_object(
    query_params: &HashMap<String, String>,
    _query_model: super::MoveQueryModel,
) -> Result<InMemDicomObject<StdDict>, Whatever> {
    let mut obj = InMemDicomObject::new_empty();

    for (key, value) in query_params {
        let tag = parse_tag(key)?;
        let vr = infer_vr(tag);

        let value = parse_query_value(value, tag, vr)?;
        let element = DataElement::new(tag, vr, value);

        obj.put(element);
    }

    Ok(obj)
}

fn parse_query_value(value: &str, tag: Tag, vr: VR) -> Result<PrimitiveValue, Whatever> {
    if value.is_empty() {
        return Ok(PrimitiveValue::Empty);
    }

    Ok(match vr {
        VR::US => PrimitiveValue::U16(parse_numeric_values(value, tag, vr)?),
        VR::SS => PrimitiveValue::I16(parse_numeric_values(value, tag, vr)?),
        VR::UL => PrimitiveValue::U32(parse_numeric_values(value, tag, vr)?),
        VR::SL => PrimitiveValue::I32(parse_numeric_values(value, tag, vr)?),
        VR::UV => PrimitiveValue::U64(parse_numeric_values(value, tag, vr)?),
        VR::SV => PrimitiveValue::I64(parse_numeric_values(value, tag, vr)?),
        VR::FL => PrimitiveValue::F32(parse_numeric_values(value, tag, vr)?),
        VR::FD => PrimitiveValue::F64(parse_numeric_values(value, tag, vr)?),
        _ => PrimitiveValue::from(value),
    })
}

fn parse_numeric_values<T>(value: &str, tag: Tag, vr: VR) -> Result<C<T>, Whatever>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    let mut values = C::new();
    for part in value.split('\\') {
        let parsed = match part.parse::<T>() {
            Ok(parsed) => parsed,
            Err(error) => snafu::whatever!(
                "Invalid value for DICOM tag {:?} with VR {:?}: {}",
                tag,
                vr,
                error
            ),
        };
        values.push(parsed);
    }
    Ok(values)
}

fn parse_move_response_command(data: &[u8]) -> Result<InMemDicomObject<StdDict>, MoveScuError> {
    let ts_implicit_rsp = dicom_transfer_syntax_registry::entries::IMPLICIT_VR_LITTLE_ENDIAN
        .erased();
    let response = InMemDicomObject::read_dataset_with_ts(data, &ts_implicit_rsp).map_err(|e| {
        MoveScuError::Other {
            message: format!("Failed to parse C-MOVE response: {}", e),
        }
    })?;

    let command_field = response
        .element(tags::COMMAND_FIELD)
        .map_err(|_| MoveScuError::Other {
            message: "Missing command field in C-MOVE response".to_string(),
        })?
        .uint16()
        .map_err(|_| MoveScuError::Other {
            message: "Invalid command field in C-MOVE response".to_string(),
        })?;
    if command_field != 0x8021 {
        return Err(MoveScuError::Other {
            message: format!("Unexpected DIMSE command 0x{command_field:04X} in C-MOVE response"),
        });
    }

    Ok(response)
}

fn warn_if_move_response_id_mismatch(response: &InMemDicomObject<StdDict>, expected: u16) {
    let actual = response
        .element(tags::MESSAGE_ID_BEING_RESPONDED_TO)
        .ok()
        .and_then(|element| element.uint16().ok());

    if actual != Some(expected) {
        tracing::warn!(
            expected_message_id = expected,
            actual_message_id = ?actual,
            "C-MOVE response Message ID differs from the request; continuing with status processing"
        );
    }
}

fn is_pending_move_status(status: u16) -> bool {
    matches!(status, 0xFF00 | 0xFF01)
}

/// Parse a tag from string (name or hex)
fn parse_tag(tag_str: &str) -> Result<Tag, Whatever> {
    // Try as tag name first
    if let Some(entry) = StandardDataDictionary.by_name(tag_str) {
        return Ok(entry.tag.inner());
    }

    // Try as hex code
    if let Some(tag) = try_parse_hex_tag(tag_str) {
        return Ok(tag);
    }

    snafu::whatever!("Unknown tag: {}", tag_str)
}

/// Try to parse hex tag in various formats
fn try_parse_hex_tag(s: &str) -> Option<Tag> {
    // Try (0010,0010) format
    if s.starts_with('(') && s.ends_with(')') {
        let inner = &s[1..s.len() - 1];
        if let Some((g, e)) = inner.split_once(',') {
            if let (Ok(group), Ok(element)) = (
                u16::from_str_radix(g.trim(), 16),
                u16::from_str_radix(e.trim(), 16),
            ) {
                return Some(Tag(group, element));
            }
        }
    }

    // Try 00100010 format
    if s.len() == 8 {
        if let (Ok(group), Ok(element)) = (
            u16::from_str_radix(&s[0..4], 16),
            u16::from_str_radix(&s[4..8], 16),
        ) {
            return Some(Tag(group, element));
        }
    }

    None
}

/// Infer VR from tag
fn infer_vr(tag: Tag) -> VR {
    StandardDataDictionary
        .by_tag(tag)
        .and_then(|e| e.vr.exact())
        .unwrap_or(VR::LO)
}

/// Extract attributes from DICOM object into HashMap
fn extract_attributes(obj: &InMemDicomObject<StdDict>) -> HashMap<String, String> {
    let mut attrs = HashMap::new();

    for elem in obj.iter() {
        if let Some(entry) = StandardDataDictionary.by_tag(elem.tag()) {
            let value = elem.to_str().unwrap_or_default().to_string();
            attrs.insert(entry.alias.to_string(), value);
        }
    }

    attrs
}

/// Main function to run C-MOVE operation
pub async fn run_move(
    args: MoveArgs,
    callbacks: MoveCallbacks,
) -> Result<MoveResult, MoveScuError> {
    let start_time = Instant::now();

    // Parse address
    let (ae_from_addr, host, port) = parse_address(&args.addr)
        .map_err(|e| MoveScuError::Other {
            message: e.to_string(),
        })?;

    let called_ae_title = ae_from_addr.as_deref().unwrap_or(&args.called_ae_title);

    if args.verbose {
        println!(
            "Connecting to {}:{} (AE: {})",
            host, port, called_ae_title
        );
    }

    // Build association options
    let client_opts = ClientAssociationOptions::new()
        .calling_ae_title(&args.calling_ae_title)
        .called_ae_title(called_ae_title)
        .max_pdu_length(args.max_pdu_length)
        .with_abstract_syntax(args.query_model.sop_class_uid());

    // Establish association
    let addr_string = format!("{}:{}", host, port);
    let mut scu = client_opts
        .establish_async(&addr_string)
        .await
        .map_err(|e| MoveScuError::Association { source: e })?;

    if args.verbose {
        println!("Association established");
        println!("Sending C-MOVE request to {}", args.move_destination);
    }

    // Find presentation context for this abstract syntax
    let pc_id = scu
        .presentation_contexts()
        .iter()
        .find(|pc| pc.abstract_syntax == args.query_model.sop_class_uid())
        .map(|pc| pc.id)
        .ok_or_else(|| MoveScuError::Other {
            message: "No accepted presentation context for C-MOVE".to_string(),
        })?;

    let transfer_syntax_uid = &scu
        .presentation_contexts()
        .iter()
        .find(|pc| pc.id == pc_id)
        .unwrap()
        .transfer_syntax;
    let transfer_syntax = dicom_transfer_syntax_registry::TransferSyntaxRegistry
        .get(transfer_syntax_uid)
        .ok_or_else(|| MoveScuError::Other {
            message: format!("Unsupported negotiated transfer syntax: {transfer_syntax_uid}"),
        })?;

    // Build C-MOVE command
    let message_id = NEXT_MOVE_MESSAGE_ID.fetch_add(1, Ordering::Relaxed);
    let message_id = if message_id == 0 {
        NEXT_MOVE_MESSAGE_ID.fetch_add(1, Ordering::Relaxed)
    } else {
        message_id
    };
    let move_cmd = move_req_command(
        args.query_model.sop_class_uid(),
        message_id,
        &args.move_destination,
        0, // Priority: MEDIUM
    );

    // Build query object
    let query_obj = build_query_object(&args.query, args.query_model).map_err(|e| {
        MoveScuError::Other {
            message: e.to_string(),
        }
    })?;

    if args.verbose {
        println!("Query parameters:");
        for (key, value) in &args.query {
            println!("  {} = {}", key, value);
        }
    }

    // Send C-MOVE-RQ command
    let mut cmd_data = Vec::new();
    let ts_implicit = dicom_transfer_syntax_registry::entries::IMPLICIT_VR_LITTLE_ENDIAN.erased();
    move_cmd
        .write_dataset_with_ts(
            &mut cmd_data,
            &ts_implicit,
        )
        .map_err(|e| MoveScuError::Other {
            message: format!("Failed to write move command: {}", e),
        })?;

    scu.send(&Pdu::PData {
        data: vec![PDataValue {
            presentation_context_id: pc_id,
            value_type: PDataValueType::Command,
            is_last: true,
            data: cmd_data,
        }],
    })
    .await
    .map_err(|e| MoveScuError::Other {
        message: format!("Failed to send C-MOVE command: {}", e),
    })?;

    // Send query dataset
    let mut query_data = Vec::new();
    query_obj
        .write_dataset_with_ts(
            &mut query_data,
            transfer_syntax,
        )
        .map_err(|e| MoveScuError::Other {
            message: format!("Failed to write query dataset: {}", e),
        })?;

    scu.send(&Pdu::PData {
        data: vec![PDataValue {
            presentation_context_id: pc_id,
            value_type: PDataValueType::Data,
            is_last: true,
            data: query_data,
        }],
    })
    .await
    .map_err(|e| MoveScuError::Other {
        message: format!("Failed to send query dataset: {}", e),
    })?;

    if args.verbose {
        println!("C-MOVE request sent, waiting for responses...");
    }

    // Receive C-MOVE responses
    let mut total = 0u32;
    let mut completed = 0u32;
    let mut failed = 0u32;
    let mut warning = 0u32;
    let mut is_pending = true;
    let response_result: Result<(), MoveScuError> = async {
        let mut command_data = Vec::new();
        while is_pending {
            let pdu = scu
                .receive()
                .await
                .map_err(|e| MoveScuError::Other {
                    message: format!("Failed to receive PDU: {}", e),
                })?;

            match pdu {
                Pdu::PData { data } => {
                    for pdata_value in data {
                        if pdata_value.presentation_context_id != pc_id {
                            return Err(MoveScuError::Other {
                                message: format!(
                                    "C-MOVE response used unexpected presentation context {}",
                                    pdata_value.presentation_context_id
                                ),
                            });
                        }
                        if pdata_value.value_type != PDataValueType::Command {
                            return Err(MoveScuError::Other {
                                message: "Unexpected dataset in C-MOVE response".to_string(),
                            });
                        }

                        command_data.extend_from_slice(&pdata_value.data);
                        if !pdata_value.is_last {
                            continue;
                        }

                        let response = parse_move_response_command(&command_data)?;
                        command_data.clear();
                        warn_if_move_response_id_mismatch(&response, message_id);

                        let status = response
                            .element(tags::STATUS)
                            .map_err(|_| MoveScuError::Other {
                                message: "Missing status in C-MOVE response".to_string(),
                            })?
                            .uint16()
                            .map_err(|_| MoveScuError::Other {
                                message: "Invalid status value".to_string(),
                            })?;

                        if let Ok(elem) = response.element(tags::NUMBER_OF_REMAINING_SUBOPERATIONS)
                        {
                            if let Ok(val) = elem.to_int::<u32>() {
                                total = completed.saturating_add(val);
                            }
                        }
                        if let Ok(elem) = response.element(tags::NUMBER_OF_COMPLETED_SUBOPERATIONS)
                        {
                            if let Ok(val) = elem.to_int::<u32>() {
                                completed = val;
                            }
                        }
                        if let Ok(elem) = response.element(tags::NUMBER_OF_FAILED_SUBOPERATIONS) {
                            if let Ok(val) = elem.to_int::<u32>() {
                                failed = val;
                            }
                        }
                        if let Ok(elem) = response.element(tags::NUMBER_OF_WARNING_SUBOPERATIONS) {
                            if let Ok(val) = elem.to_int::<u32>() {
                                warning = val;
                            }
                        }

                        match status {
                            status if is_pending_move_status(status) => {
                                if args.verbose {
                                    println!(
                                        "Sub-operations: {} completed, {} remaining, {} failed, {} warning",
                                        completed,
                                        total.saturating_sub(completed),
                                        failed,
                                        warning
                                    );
                                }

                                if let Some(ref callback) = callbacks.on_sub_operation {
                                    let event = MoveSubOperationEvent {
                                        message: format!(
                                            "Sub-operation in progress: {} of {} completed",
                                            completed, total
                                        ),
                                        data: Some(MoveSubOperationData {
                                            remaining: total.saturating_sub(completed),
                                            completed,
                                            failed,
                                            warning,
                                        }),
                                    };
                                    callback.call(Ok(event), ThreadsafeFunctionCallMode::Blocking);
                                }
                            }
                            0x0000 => {
                                if args.verbose {
                                    println!("C-MOVE completed successfully");
                                    println!("Final: {} completed, {} failed, {} warning", completed, failed, warning);
                                }
                                is_pending = false;
                            }
                            0xB000 => {
                                if args.verbose {
                                    println!("C-MOVE completed with warnings");
                                }
                                is_pending = false;
                            }
                            _ => {
                                let error_msg = response
                                    .element(tags::ERROR_COMMENT)
                                    .ok()
                                    .and_then(|e| e.to_str().ok())
                                    .map(|s| s.to_string())
                                    .unwrap_or_else(|| "Unknown error".to_string());

                                return Err(MoveScuError::MoveFailed {
                                    message: format!(
                                        "C-MOVE failed with status 0x{:04X}: {}",
                                        status, error_msg
                                    ),
                                });
                            }
                        }

                        if !is_pending {
                            break;
                        }
                    }
                }
                Pdu::ReleaseRQ => {
                    scu.send(&Pdu::ReleaseRP)
                        .await
                        .map_err(|e| MoveScuError::Other {
                            message: format!("Failed to send release response: {}", e),
                        })?;
                    return Err(MoveScuError::Other {
                        message: "Association released before the final C-MOVE response".to_string(),
                    });
                }
                Pdu::AbortRQ { source } => {
                    return Err(MoveScuError::Other {
                        message: format!("Association aborted by {:?}", source),
                    });
                }
                _ => {
                    return Err(MoveScuError::Other {
                        message: format!("Unexpected PDU while waiting for C-MOVE response: {:?}", pdu),
                    });
                }
            }
        }
        Ok(())
    }
    .await;

    if let Err(error) = response_result {
        if matches!(&error, MoveScuError::MoveFailed { .. }) {
            let _ = scu.release().await;
        } else {
            let _ = scu.abort().await;
        }
        return Err(error);
    }

    // Release association
    scu.release()
        .await
        .map_err(|e| MoveScuError::Other {
            message: format!("Failed to release association: {}", e),
        })?;

    let duration = start_time.elapsed();

    if args.verbose {
        println!("Association released");
        println!("Total time: {:.2}s", duration.as_secs_f64());
    }

    // Emit completed event
    if let Some(ref callback) = callbacks.on_completed {
        let event = MoveCompletedEvent {
            message: format!(
                "C-MOVE completed: {} of {} instances in {:.2}s",
                completed,
                total,
                duration.as_secs_f64()
            ),
            data: Some(MoveCompletedData {
                total,
                completed,
                failed,
                warning,
                duration_seconds: duration.as_secs_f64(),
            }),
        };
        callback.call(Ok(event), ThreadsafeFunctionCallMode::Blocking);
    }

    Ok(MoveResult {
        total,
        completed,
        failed,
        warning,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded_move_response(command_field: u16, responded_to: u16) -> Vec<u8> {
        let response = InMemDicomObject::command_from_element_iter([
            DataElement::new(
                tags::COMMAND_FIELD,
                VR::US,
                dicom_value!(U16, [command_field]),
            ),
            DataElement::new(
                tags::MESSAGE_ID_BEING_RESPONDED_TO,
                VR::US,
                dicom_value!(U16, [responded_to]),
            ),
            DataElement::new(tags::STATUS, VR::US, dicom_value!(U16, [0x0000])),
        ]);
        let mut bytes = Vec::new();
        response
            .write_dataset_with_ts(
                &mut bytes,
                &dicom_transfer_syntax_registry::entries::IMPLICIT_VR_LITTLE_ENDIAN.erased(),
            )
            .unwrap();
        bytes
    }

    #[test]
    fn accepts_c_move_response_for_the_active_message_id() {
        let bytes = encoded_move_response(0x8021, 17);

        assert!(parse_move_response_command(&bytes).is_ok());
    }

    #[test]
    fn accepts_c_move_response_for_a_different_message_id() {
        let bytes = encoded_move_response(0x8021, 18);

        assert!(parse_move_response_command(&bytes).is_ok());
    }

    #[test]
    fn rejects_non_move_response_commands() {
        let bytes = encoded_move_response(0x8020, 17);

        assert!(parse_move_response_command(&bytes).is_err());
    }

    #[test]
    fn recognizes_both_pending_move_statuses() {
        assert!(is_pending_move_status(0xFF00));
        assert!(is_pending_move_status(0xFF01));
        assert!(!is_pending_move_status(0x0000));
    }

    #[test]
    fn query_builder_parses_numeric_values_using_the_vr() {
        let query = HashMap::from([("00280010".to_string(), "512\\1024".to_string())]);
        let object = build_query_object(&query, super::super::MoveQueryModel::StudyRoot).unwrap();
        let element = object.element(Tag(0x0028, 0x0010)).unwrap();

        assert!(matches!(element.value().primitive(), Some(PrimitiveValue::U16(values)) if values.as_slice() == [512, 1024]));
    }

    #[test]
    fn query_builder_rejects_invalid_numeric_values() {
        let query = HashMap::from([("00280010".to_string(), "not-a-number".to_string())]);

        assert!(build_query_object(&query, super::super::MoveQueryModel::StudyRoot).is_err());
    }
}
