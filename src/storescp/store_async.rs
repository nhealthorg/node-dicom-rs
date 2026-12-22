use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use dicom_dictionary_std::tags;
use dicom_encoding::transfer_syntax::TransferSyntaxIndex;
use dicom_object::{FileMetaTableBuilder, InMemDicomObject};
use dicom_transfer_syntax_registry::TransferSyntaxRegistry;
use dicom_core::{dicom_value, DataElement, DicomValue, PrimitiveValue, Tag, VR, header::Header};
use dicom_ul::{
    association::{Association, ServerAssociation},
    pdu::{PDataValueType, PresentationContextResultReason},
    Pdu,
};
use snafu::{OptionExt, Report, ResultExt, Whatever};
use tokio::sync::Mutex;
use tokio::time::sleep;
use tracing::{debug, info, warn, error};
use serde::Serialize;
use async_trait::async_trait;

use crate::storescp::{create_cecho_response, create_cstore_response, transfer::ABSTRACT_SYNTAXES, ScpEventDetails, StudyHierarchyData, SeriesHierarchyData, InstanceHierarchyData};
use crate::object::extract_frame_metadata_from_dataset;
use crate::utils::{build_s3_bucket, s3_put_object, CustomTag};
use crate::utils::dicom_tags::{parse_tag, get_tag_scope, TagScope};

fn valid_uid(uid: &str) -> bool {
    uid.len() <= 64 && uid.contains('.') && uid.split('.').all(|part| {
        !part.is_empty()
            && (part.len() == 1 || !part.starts_with('0'))
            && part.bytes().all(|byte| byte.is_ascii_digit())
    })
}

fn stored_identity(obj: &InMemDicomObject) -> Option<(String, String, String)> {
    fn read(obj: &InMemDicomObject, tag: dicom_core::Tag) -> Option<String> {
        let value = obj.element(tag).ok()?.to_str().ok()?;
        let value = value.trim_end_matches('\0');
        valid_uid(value).then(|| value.to_owned())
    }

    Some((
        read(obj, tags::STUDY_INSTANCE_UID)?,
        read(obj, tags::SERIES_INSTANCE_UID)?,
        read(obj, tags::SOP_INSTANCE_UID)?,
    ))
}

fn identity_tag(tag: Tag) -> bool {
    matches!(tag, tags::STUDY_INSTANCE_UID | tags::SERIES_INSTANCE_UID | tags::SOP_INSTANCE_UID
        | tags::REFERENCED_SOP_INSTANCE_UID | tags::REFERENCED_SOP_INSTANCE_UID_IN_FILE
        | tags::FRAME_OF_REFERENCE_UID | tags::REFERENCED_FRAME_OF_REFERENCE_UID
        | tags::RELATED_FRAME_OF_REFERENCE_UID | tags::SOURCE_FRAME_OF_REFERENCE_UID
        | tags::TARGET_FRAME_OF_REFERENCE_UID | tags::SYNCHRONIZATION_FRAME_OF_REFERENCE_UID
        | tags::VOLUME_FRAME_OF_REFERENCE_UID | tags::TABLE_FRAME_OF_REFERENCE_UID
        | tags::EQUIPMENT_FRAME_OF_REFERENCE_UID | tags::CONCATENATION_UID
        | tags::DIMENSION_ORGANIZATION_UID | tags::IRRADIATION_EVENT_UID | tags::TRACKING_UID)
}

fn collect_identity_uids(obj: &InMemDicomObject, uids: &mut BTreeSet<String>) -> Result<(), &'static str> {
    for element in obj.iter() {
        if let Some(items) = element.items() {
            for item in items {
                collect_identity_uids(item, uids)?;
            }
        } else if identity_tag(element.tag()) {
            for value in element.to_multi_str().map_err(|_| "invalid identity UID value")?.iter() {
                let uid = value.trim_end_matches('\0');
                if uid.is_empty() { continue; }
                if !valid_uid(uid) { return Err("invalid identity UID"); }
                uids.insert(uid.to_owned());
            }
        }
    }
    Ok(())
}

fn rewrite_identity_uids(obj: &mut InMemDicomObject, map: &HashMap<String, String>) {
    let tags: Vec<_> = obj.iter().filter(|e| e.items().is_some() || identity_tag(e.tag())).map(|e| e.tag()).collect();
    for tag in tags {
        obj.update_value(tag, |value| {
            if let Some(items) = value.items_mut() {
                for item in items {
                    rewrite_identity_uids(item, map);
                }
            } else if let Ok(values) = value.to_multi_str() {
                let rewritten = values.iter().map(|value| {
                    map.get(value.trim_end_matches('\0')).cloned().unwrap_or_else(|| value.clone())
                }).collect();
                *value = DicomValue::Primitive(PrimitiveValue::Strs(rewritten));
            }
        });
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UidStoreResponse {
    tags: HashMap<String, String>,
    uid_map: HashMap<String, String>,
}

async fn send_cstore_response(
    association: &mut dicom_ul::association::server::AsyncServerAssociation<tokio::net::TcpStream>,
    context_id: u8,
    message_id: u16,
    sop_class_uid: &str,
    sop_instance_uid: &str,
    status: u16,
) -> Result<(), Whatever> {
    let ts = dicom_transfer_syntax_registry::entries::IMPLICIT_VR_LITTLE_ENDIAN.erased();
    let mut data = Vec::new();
    create_cstore_response(message_id, sop_class_uid, sop_instance_uid, status)
        .write_dataset_with_ts(&mut data, &ts)
        .whatever_context("could not write C-STORE response")?;
    association.send(&Pdu::PData {
        data: vec![dicom_ul::pdu::PDataValue {
            presentation_context_id: context_id,
            value_type: PDataValueType::Command,
            is_last: true,
            data,
        }],
    }).await.whatever_context("failed to send C-STORE response")
}

// New hierarchy for OnStudyCompleted event
#[derive(Clone, Debug, Serialize)]
struct StudyHierarchy {
    #[serde(rename = "studyInstanceUid")]
    study_instance_uid: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    tags: Option<HashMap<String, String>>,
    series: Vec<SeriesHierarchy>,
    project_id: Option<String>,
    called_ae_title: Option<String>,
    calling_ae_title: Option<String>,
    move_originator_ae_title: Option<String>,
    move_originator_message_id: Option<u16>,
}

#[derive(Clone, Debug, Serialize)]
struct SeriesHierarchy {
    #[serde(rename = "seriesInstanceUid")]
    series_instance_uid: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    tags: Option<HashMap<String, String>>,
    instances: Vec<InstanceHierarchy>,
}

#[derive(Clone, Debug, Serialize)]
struct InstanceHierarchy {
    #[serde(rename = "sopInstanceUid")]
    sop_instance_uid: String,
    #[serde(rename = "sopClassUid")]
    sop_class_uid: String,
    #[serde(rename = "transferSyntaxUid")]
    transfer_syntax_uid: String,
    file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    tags: Option<HashMap<String, String>>,
    #[serde(skip)]
    frame_metadata: Option<crate::object::ExtractedFrameMetadata>,
}

lazy_static::lazy_static! {
    static ref STUDY_STORE: Mutex<HashMap<String, StudyHierarchy>> = Mutex::new(HashMap::new());
}

/// Extract tags from InMemDicomObject as flat structure
fn extract_tags_flat(
    obj: &InMemDicomObject<dicom_dictionary_std::StandardDataDictionary>,
    tag_names: &[String],
    custom_tags: &[CustomTag],
) -> HashMap<String, String> {
    let mut result = HashMap::new();
    
    for tag_name in tag_names {
        if let Ok(tag) = parse_tag(tag_name) {
            if let Ok(elem) = obj.element(tag) {
                if let Ok(value_str) = elem.to_str() {
                    result.insert(tag_name.clone(), value_str.to_string());
                }
            }
        }
    }
    
    for custom_tag in custom_tags {
        if let Ok(tag) = parse_tag(&custom_tag.tag) {
            if let Ok(elem) = obj.element(tag) {
                if let Ok(value_str) = elem.to_str() {
                    result.insert(custom_tag.name.clone(), value_str.to_string());
                }
            }
        }
    }
    
    result
}

/// Extract tags at specific hierarchy level (study/series/instance) based on scope
fn extract_at_hierarchy_level(
    obj: &InMemDicomObject<dicom_dictionary_std::StandardDataDictionary>,
    tag_names: &[String],
    custom_tags: &[CustomTag],
    level: HierarchyLevel,
) -> HashMap<String, String> {
    let mut result = HashMap::new();
    
    for tag_name in tag_names {
        if let Ok(tag) = parse_tag(tag_name) {
            if let Ok(elem) = obj.element(tag) {
                if let Ok(value_str) = elem.to_str() {
                    let scope = get_tag_scope(tag);
                    let include = match level {
                        HierarchyLevel::Study => matches!(scope, TagScope::Patient | TagScope::Study),
                        HierarchyLevel::Series => matches!(scope, TagScope::Series),
                        HierarchyLevel::Instance => matches!(scope, TagScope::Instance | TagScope::Equipment),
                    };
                    
                    if include {
                        result.insert(tag_name.clone(), value_str.to_string());
                    }
                }
            }
        }
    }
    
    // Custom tags always go to instance level
    if matches!(level, HierarchyLevel::Instance) {
        for custom_tag in custom_tags {
            if let Ok(tag) = parse_tag(&custom_tag.tag) {
                if let Ok(elem) = obj.element(tag) {
                    if let Ok(value_str) = elem.to_str() {
                        result.insert(custom_tag.name.clone(), value_str.to_string());
                    }
                }
            }
        }
    }
    
    result
}

#[derive(Debug, Clone, Copy)]
enum HierarchyLevel {
    Study,
    Series,
    Instance,
}

pub async fn run_store_async(
    scu_stream: tokio::net::TcpStream,
    args: &crate::storescp::StoreScp,
    on_file_stored: impl Fn(ScpEventDetails) + Send + 'static,
    on_study_completed: Arc<Mutex<dyn Fn(StudyHierarchyData) + Send + 'static>>
) -> Result<(), Whatever> {
    // Access fields directly instead of destructuring due to #[napi] wrapper
    let verbose = &args.verbose;
    let calling_ae_title = &args.called_ae_title;
    let strict = &args.strict;
    let max_pdu_length = &args.max_pdu_length;
    let out_dir = &args.out_dir;
    let study_timeout = &args.study_timeout;
    let storage_backend = &args.storage_backend;
    let s3_config = &args.s3_config;
    let store_with_file_meta = &args.store_with_file_meta;
    let extract_tags = &args.extract_tags;
    let extract_custom_tags = &args.extract_custom_tags;
    let abstract_syntax_mode = &args.abstract_syntax_mode;
    let abstract_syntaxes = &args.abstract_syntaxes;
    let transfer_syntax_mode = &args.transfer_syntax_mode;
    let transfer_syntaxes = &args.transfer_syntaxes;
    let on_before_store = &args.on_before_store;

    let mut options = dicom_ul::association::ServerAssociationOptions::new()
        .ae_access_control(args.access_control())
        .ae_title(calling_ae_title)
        .strict(*strict)
        .max_pdu_length(*max_pdu_length);
    if let Some(timeout_seconds) = args.read_timeout_seconds {
        options = options.read_timeout(Duration::from_secs(timeout_seconds.into()));
    }
    if let Some(timeout_seconds) = args.write_timeout_seconds {
        options = options.write_timeout(Duration::from_secs(timeout_seconds.into()));
    }

    // Configure abstract syntaxes based on mode
    use crate::storescp::{AbstractSyntaxMode, TransferSyntaxMode};
    match abstract_syntax_mode {
        AbstractSyntaxMode::All => {
            options = options.promiscuous(true);
        },
        AbstractSyntaxMode::AllStorage => {
            // Use the default list of storage SOP classes
            for uid in ABSTRACT_SYNTAXES {
                options = options.with_abstract_syntax(*uid);
            }
        },
        AbstractSyntaxMode::Custom => {
            // Use user-provided list
            use crate::storescp::sop_classes::map_sop_class_name;
            for name_or_uid in abstract_syntaxes {
                let uid = map_sop_class_name(name_or_uid).unwrap_or(&name_or_uid);
                options = options.with_abstract_syntax(uid);
            }
        }
    }

    // Configure transfer syntaxes based on mode
    match transfer_syntax_mode {
        TransferSyntaxMode::All => {
            for ts in TransferSyntaxRegistry.iter() {
                if !ts.is_unsupported() {
                    options = options.with_transfer_syntax(ts.uid());
                }
            }
        },
        TransferSyntaxMode::UncompressedOnly => {
            options = options
                .with_transfer_syntax("1.2.840.10008.1.2")      // Implicit VR Little Endian
                .with_transfer_syntax("1.2.840.10008.1.2.1");   // Explicit VR Little Endian
        },
        TransferSyntaxMode::Custom => {
            // Use user-provided list
            use crate::storescp::sop_classes::map_transfer_syntax_name;
            for name_or_uid in transfer_syntaxes {
                let uid = map_transfer_syntax_name(name_or_uid).unwrap_or(&name_or_uid);
                options = options.with_transfer_syntax(uid);
            }
        }
    }

    let peer_addr = scu_stream.peer_addr().ok();
    let association = options
        .establish_async(scu_stream)
        .await
        .whatever_context("could not establish association")?;

    info!("New association from {}", association.peer_ae_title());
    if *verbose {
        debug!(
            "> Presentation contexts: {:?}",
            association.presentation_contexts()
        );
    }
    debug!(
        "#accepted_presentation_contexts={}, acceptor_max_pdu_length={}, requestor_max_pdu_length={}",
        association.presentation_contexts()
            .iter()
            .filter(|pc| pc.reason == PresentationContextResultReason::Acceptance)
            .count(),
        association.acceptor_max_pdu_length(),
        association.requestor_max_pdu_length(),
    );

    let peer_title = association.peer_ae_title().to_string();
    let called_ae_title = association.called_ae_title().to_string();
    let peer_address = peer_addr.map(|address| address.ip().to_string());
    inner(
        association,
        *verbose,
        out_dir,
        *study_timeout,
        storage_backend,
        s3_config,
        *store_with_file_meta,
        args,
        extract_tags,
        extract_custom_tags,
        on_before_store,
        &called_ae_title,
        &peer_title,
        peer_address.as_deref(),
        on_file_stored,
        on_study_completed,
    )
    .await?;

    if let Some(peer_addr) = peer_addr {
        info!(
            "Dropping connection with {} ({})",
            peer_title,
            peer_addr
        );
    } else {
        info!("Dropping connection with {}", peer_title);
    }

    Ok(())
}

async fn inner(
    mut association: dicom_ul::association::server::AsyncServerAssociation<tokio::net::TcpStream>,
    verbose: bool,
    out_dir: &Option<String>,
    study_timeout: u32,
    storage_backend: &crate::storescp::StorageBackendType,
    s3_config: &Option<crate::storescp::S3Config>,
    store_with_file_meta: bool,
    args: &crate::storescp::StoreScp,
    extract_tags: &[String],
    extract_custom_tags: &[CustomTag],
    on_before_store: &Option<(Arc<napi::threadsafe_function::ThreadsafeFunction<String, napi::bindgen_prelude::Promise<String>>>, bool)>,
    called_ae_title: &str,
    calling_ae_title: &str,
    peer_address: Option<&str>,
    on_file_stored: impl Fn(ScpEventDetails) + Send + 'static,
    on_study_completed: Arc<Mutex<dyn Fn(StudyHierarchyData) + Send + 'static>>
) -> Result<(), Whatever>
{
    let study_timeout_duration = Duration::from_secs(study_timeout as u64);

    let mut instance_buffer: Vec<u8> = Vec::with_capacity(1024 * 1024);
    let mut msgid = 1;
    let mut sop_class_uid = "".to_string();
    let mut sop_instance_uid = "".to_string();

    let mut pending_route: Option<(String, Option<String>, Option<u16>)> = None;

    loop {
        match association.receive().await {
            Ok(mut pdu) => {
                if verbose {
                    debug!("scu ----> scp: {}", pdu.short_description());
                }
                match pdu {
                    Pdu::PData { ref mut data } => {
                        if data.is_empty() {
                            debug!("Ignoring empty PData PDU");
                            continue;
                        }

                        for data_value in data {
                            if data_value.value_type == PDataValueType::Data && !data_value.is_last
                            {
                                instance_buffer.append(&mut data_value.data);
                            } else if data_value.value_type == PDataValueType::Command
                                && data_value.is_last
                            {
                                // commands are always in implicit VR LE
                                let ts =
                                    dicom_transfer_syntax_registry::entries::IMPLICIT_VR_LITTLE_ENDIAN
                                        .erased();
                                let data_value = &data_value;
                                let v = &data_value.data;

                                let obj = InMemDicomObject::read_dataset_with_ts(v.as_slice(), &ts)
                                    .whatever_context("failed to read incoming DICOM command")?;
                                let command_field = obj
                                    .element(tags::COMMAND_FIELD)
                                    .whatever_context("Missing Command Field")?
                                    .uint16()
                                    .whatever_context("Command Field is not an integer")?;

                                if command_field == 0x0030 {
                                    // Handle C-ECHO-RQ
                                    let cecho_response = create_cecho_response(msgid);
                                    let mut cecho_data = Vec::new();

                                    cecho_response
                                        .write_dataset_with_ts(&mut cecho_data, &ts)
                                        .whatever_context(
                                            "could not write C-ECHO response object",
                                        )?;

                                    let pdu_response = Pdu::PData {
                                        data: vec![dicom_ul::pdu::PDataValue {
                                            presentation_context_id: data_value
                                                .presentation_context_id,
                                            value_type: PDataValueType::Command,
                                            is_last: true,
                                            data: cecho_data,
                                        }],
                                    };
                                    association.send(&pdu_response).await.whatever_context(
                                        "failed to send C-ECHO response object to SCU",
                                    )?;
                                } else {
                                    msgid = obj
                                        .element(tags::MESSAGE_ID)
                                        .whatever_context("Missing Message ID")?
                                        .to_int()
                                        .whatever_context("Message ID is not an integer")?;
                                    sop_class_uid = obj
                                        .element(tags::AFFECTED_SOP_CLASS_UID)
                                        .whatever_context("missing Affected SOP Class UID")?
                                        .to_str()
                                        .whatever_context(
                                            "could not retrieve Affected SOP Class UID",
                                        )?
                                        .to_string();
                                    sop_instance_uid = obj
                                        .element(tags::AFFECTED_SOP_INSTANCE_UID)
                                        .whatever_context("missing Affected SOP Instance UID")?
                                        .to_str()
                                        .whatever_context(
                                            "could not retrieve Affected SOP Instance UID",
                                        )?
                                        .to_string();

                                    let direct_route = args.project_ae_routes.iter()
                                        .find(|route| route.called_ae_title == called_ae_title);
                                    let originator_ae_title = obj
                                        .element(tags::MOVE_ORIGINATOR_APPLICATION_ENTITY_TITLE)
                                        .ok()
                                        .and_then(|element| element.to_str().ok())
                                        .map(|value| value.trim_end_matches(|character| character == '\0' || character == ' ').to_string());
                                    let originator_message_id = obj
                                        .element(tags::MOVE_ORIGINATOR_MESSAGE_ID)
                                        .ok()
                                        .and_then(|element| element.to_int::<u16>().ok());
                                    let move_route = originator_ae_title.as_deref().and_then(|originator| {
                                        args.project_move_ae_routes.iter()
                                            .find(|route| route.move_originator_ae_title == originator)
                                    });
                                    pending_route = crate::storescp::resolve_ingress_route(
                                        called_ae_title,
                                        &args.called_ae_title,
                                        direct_route,
                                        move_route,
                                        originator_ae_title.as_deref(),
                                        originator_message_id,
                                        calling_ae_title,
                                    );
                                }
                                instance_buffer.clear();
                            } else if data_value.value_type == PDataValueType::Data
                                && data_value.is_last
                            {
                                instance_buffer.append(&mut data_value.data);

                                let presentation_context = association
                                    .presentation_contexts()
                                    .iter()
                                    .find(|pc| pc.id == data_value.presentation_context_id)
                                    .whatever_context("missing presentation context")?;
                                let ts = &presentation_context.transfer_syntax;
                                let transfer_syntax_uid = ts.to_string();

                                let obj = InMemDicomObject::read_dataset_with_ts(
                                    instance_buffer.as_slice(),
                                    TransferSyntaxRegistry.get(ts).unwrap(),
                                )
                                .whatever_context("failed to read DICOM data object")?;
                                let route_has_storage = pending_route.as_ref().is_some_and(|route| {
                                    args.project_storages.iter().any(|storage| storage.project_id == route.0)
                                });
                                if !route_has_storage && (!args.project_storages.is_empty() || pending_route.is_some()) {
                                    send_cstore_response(&mut association, data_value.presentation_context_id,
                                        msgid, &sop_class_uid, &sop_instance_uid, 0xA700).await?;
                                    instance_buffer.clear();
                                    pending_route = None;
                                    continue;
                                }
                                // Extract metadata as flat tags BEFORE saving
                                let mut tags = if !extract_tags.is_empty() || !extract_custom_tags.is_empty() {
                                    Some(extract_tags_flat(&obj, extract_tags, extract_custom_tags))
                                } else {
                                    None
                                };

                                let mut obj_to_save = obj;
                                if let Some((callback_arc, with_uid_map)) = on_before_store {
                                    let result: Result<(), &'static str> = async {
                                        let extracted = tags.as_mut().ok_or("no extraction configured")?;
                                        let mut uids = BTreeSet::new();
                                        let json = if *with_uid_map {
                                            stored_identity(&obj_to_save).ok_or("invalid original identity")?;
                                            collect_identity_uids(&obj_to_save, &mut uids)?;
                                            serde_json::to_string(&serde_json::json!({ "tags": extracted, "uids": uids }))
                                        } else {
                                            serde_json::to_string(extracted)
                                        }.map_err(|_| "could not encode extracted tags")?;
                                        let promise = callback_arc.call_async(Ok(json)).await
                                            .map_err(|_| "callback invocation failed")?;
                                        let json = promise.await.map_err(|_| "callback rejected")?;
                                        let updates = if *with_uid_map {
                                            let response = serde_json::from_str::<UidStoreResponse>(&json)
                                                .map_err(|_| "invalid UID callback response")?;
                                            let targets: BTreeSet<_> = response.uid_map.values().collect();
                                            if response.uid_map.len() != uids.len() || targets.len() != uids.len()
                                                || !uids.iter().all(|uid| response.uid_map.get(uid)
                                                    .is_some_and(|target| valid_uid(target) && !uids.contains(target))) {
                                                return Err("invalid or incomplete UID mapping");
                                            }
                                            rewrite_identity_uids(&mut obj_to_save, &response.uid_map);
                                            response.tags
                                        } else {
                                            serde_json::from_str::<HashMap<String, String>>(&json)
                                                .map_err(|_| "callback must return a JSON object of tag strings")?
                                        };
                                        for (name, value) in updates {
                                            let tag = parse_tag(&name).map_err(|_| "callback returned an unknown tag")?;
                                            if *with_uid_map && identity_tag(tag) {
                                                return Err("identity updates must use the UID mapping");
                                            }
                                            if obj_to_save.element(tag).ok()
                                                .and_then(|element| element.to_str().ok())
                                                .as_deref() != Some(value.as_str())
                                            {
                                                let vr = obj_to_save.element(tag).map(|element| element.vr())
                                                    .unwrap_or(match tag {
                                                        tags::PATIENT_NAME => VR::PN,
                                                        tags::PATIENT_BIRTH_DATE => VR::DA,
                                                        tags::PATIENT_SEX => VR::CS,
                                                        tags::STUDY_INSTANCE_UID | tags::SERIES_INSTANCE_UID
                                                        | tags::SOP_INSTANCE_UID | tags::FRAME_OF_REFERENCE_UID => VR::UI,
                                                        _ => VR::LO,
                                                    });
                                                if tag == tags::SOP_CLASS_UID {
                                                    return Err("callback cannot change SOP Class UID");
                                                }
                                                if matches!(tag, tags::STUDY_INSTANCE_UID | tags::SERIES_INSTANCE_UID
                                                    | tags::SOP_INSTANCE_UID | tags::FRAME_OF_REFERENCE_UID) && !valid_uid(&value) {
                                                    return Err("callback returned an invalid identity UID");
                                                }
                                                obj_to_save.put(DataElement::new(tag, vr, dicom_value!(Str, value.as_str())));
                                            }
                                        }
                                        *extracted = extract_tags_flat(&obj_to_save, extract_tags, extract_custom_tags);
                                        Ok(())
                                    }.await;
                                    if let Err(reason) = result {
                                        warn!("C-STORE rejected before storage: {}", reason);
                                        send_cstore_response(&mut association, data_value.presentation_context_id,
                                            msgid, &sop_class_uid, &sop_instance_uid, 0xC000).await?;
                                        continue;
                                    }
                                }
                                
                                let Some((study_instance_uid, series_instance_uid, stored_sop_instance_uid)) = stored_identity(&obj_to_save) else {
                                    warn!("C-STORE rejected before storage: invalid dataset identity");
                                    send_cstore_response(&mut association, data_value.presentation_context_id,
                                        msgid, &sop_class_uid, &sop_instance_uid, 0xC000).await?;
                                    continue;
                                };
                                let project_id = pending_route.as_ref().map(|route| route.0.as_str());
                                let move_originator_ae_title = pending_route.as_ref()
                                    .and_then(|route| route.1.as_deref());
                                let move_originator_message_id = pending_route.as_ref()
                                    .and_then(|route| route.2);
                                let project_storage = project_id.and_then(|project_id| {
                                    args.project_storages.iter().find(|storage| storage.project_id == project_id)
                                });
                                let selected_backend = project_storage
                                    .map(|storage| &storage.storage_backend)
                                    .unwrap_or(storage_backend);
                                let selected_s3_config = project_storage
                                    .and_then(|storage| storage.s3_config.as_ref())
                                    .or(s3_config.as_ref());
                                let selected_out_dir = project_storage
                                    .and_then(|storage| storage.out_dir.as_ref())
                                    .or(out_dir.as_ref());
                                let storage_backend: Box<dyn StorageBackend> = match selected_backend {
                                    crate::storescp::StorageBackendType::Filesystem => {
                                        Box::new(FilesystemBackend {
                                            out_dir: selected_out_dir.cloned().unwrap_or_else(|| ".".to_string()),
                                        })
                                    },
                                    crate::storescp::StorageBackendType::S3 => {
                                        let config = selected_s3_config.cloned()
                                            .whatever_context("S3 config missing for resolved project")?;
                                        let bucket = build_s3_bucket(&config);
                                        Box::new(S3Backend { bucket })
                                    },
                                };
                                let mut file_path = PathBuf::from(selected_out_dir.map(String::as_str).unwrap_or("."));
                                if let Some(project_id) = project_id {
                                    file_path.push(project_id);
                                }
                                file_path.push(&study_instance_uid);
                                file_path.push(&series_instance_uid);
                                file_path.push(format!("{stored_sop_instance_uid}.dcm"));
                                let file_meta = FileMetaTableBuilder::new()
                                    .media_storage_sop_class_uid(
                                        obj_to_save.element(tags::SOP_CLASS_UID)
                                            .whatever_context("missing SOP Class UID")?
                                            .to_str()
                                            .whatever_context("could not retrieve SOP Class UID")?,
                                    )
                                    .media_storage_sop_instance_uid(&stored_sop_instance_uid)
                                    .transfer_syntax(ts)
                                    .build()
                                    .whatever_context("failed to build DICOM meta file information")?;
                                let obj_for_file = obj_to_save.clone();
                                let file_obj = obj_for_file.with_exact_meta(file_meta);
                                let mut dicom_bytes = Vec::new();
                                if store_with_file_meta {
                                    // Write complete DICOM file with file meta header
                                    file_obj.write_all(&mut dicom_bytes).whatever_context("could not serialize DICOM object")?;
                                } else {
                                    // Write dataset-only (more efficient, standard for PACS)
                                    file_obj.write_dataset_with_ts(&mut dicom_bytes, TransferSyntaxRegistry.get(ts).unwrap()).whatever_context("could not serialize DICOM object")?;
                                }
                                let storage_key = file_path.strip_prefix(std::path::Path::new(selected_out_dir.map(String::as_str).unwrap_or(".")))
                                    .unwrap_or(&file_path)
                                    .to_string_lossy()
                                    .replace('\\', "/");
                                storage_backend.store_file(&storage_key, &dicom_bytes).await.whatever_context("failed to store file")?;
                                info!("Stored {}", storage_key);
                                let file_path_str = match selected_backend {
                                    crate::storescp::StorageBackendType::Filesystem => file_path.display().to_string(),
                                    crate::storescp::StorageBackendType::S3 => format!("s3://{}/{}", selected_s3_config.unwrap().bucket, storage_key),
                                };

                                let frame_metadata = args.extract_frame_metadata.as_ref()
                                    .map(|options| extract_frame_metadata_from_dataset(&obj_to_save, options));

                                // Emit the OnFileStored event with flat tags
                                on_file_stored(ScpEventDetails {
                                    file: Some(file_path_str.clone()),
                                    sop_instance_uid: Some(stored_sop_instance_uid.clone()),
                                    sop_class_uid: Some(sop_class_uid.clone()),
                                    transfer_syntax_uid: Some(transfer_syntax_uid.clone()),
                                    study_instance_uid: Some(study_instance_uid.clone()),
                                    series_instance_uid: Some(series_instance_uid.clone()),
                                    tags,
                                    frame_metadata: frame_metadata.clone(),
                                    error: None,
                                    study: None,
                                    project_id: project_id.map(str::to_string),
                                    called_ae_title: Some(called_ae_title.to_string()),
                                    calling_ae_title: Some(calling_ae_title.to_string()),
                                    move_originator_ae_title: move_originator_ae_title.map(str::to_string),
                                    move_originator_message_id,
                                });

                                // Update global study store with hierarchy
                                // Extract tags at each hierarchy level (study, series, instance)
                                // Use obj_to_save (which has modified tags from onBeforeStore) instead of original obj
                                {
                                    let mut store = STUDY_STORE.lock().await;
                                    
                                    // Extract tags by hierarchy level for organized structure
                                    let study_tags = if !extract_tags.is_empty() || !extract_custom_tags.is_empty() {
                                        let tags = extract_at_hierarchy_level(
                                            &obj_to_save, extract_tags, extract_custom_tags, HierarchyLevel::Study
                                        );
                                        if tags.is_empty() { None } else { Some(tags) }
                                    } else {
                                        None
                                    };
                                    
                                    let series_tags = if !extract_tags.is_empty() || !extract_custom_tags.is_empty() {
                                        let tags = extract_at_hierarchy_level(
                                            &obj_to_save, extract_tags, extract_custom_tags, HierarchyLevel::Series
                                        );
                                        if tags.is_empty() { None } else { Some(tags) }
                                    } else {
                                        None
                                    };
                                    
                                    let instance_tags = if !extract_tags.is_empty() || !extract_custom_tags.is_empty() {
                                        let tags = extract_at_hierarchy_level(
                                            &obj_to_save, extract_tags, extract_custom_tags, HierarchyLevel::Instance
                                        );
                                        if tags.is_empty() { None } else { Some(tags) }
                                    } else {
                                        None
                                    };
                                    
                                    let study_store_key = format!("{}:{}", project_id.unwrap_or("legacy"), study_instance_uid);
                                    let study = store.entry(study_store_key.clone()).or_insert_with(|| StudyHierarchy {
                                        study_instance_uid: study_instance_uid.clone(),
                                        tags: study_tags.clone(),
                                        series: Vec::new(),
                                        project_id: project_id.map(str::to_string),
                                        called_ae_title: Some(called_ae_title.to_string()),
                                        calling_ae_title: Some(calling_ae_title.to_string()),
                                        move_originator_ae_title: move_originator_ae_title.map(str::to_string),
                                        move_originator_message_id,
                                    });

                                    let series_entry = study.series.iter_mut().find(|s| s.series_instance_uid == series_instance_uid);
                                    let instance_hierarchy = InstanceHierarchy {
                                        sop_instance_uid: stored_sop_instance_uid.clone(),
                                        sop_class_uid: sop_class_uid.clone(),
                                        transfer_syntax_uid: transfer_syntax_uid.clone(),
                                        file: file_path_str.clone(),
                                        tags: instance_tags.clone(),
                                        frame_metadata: frame_metadata.clone(),
                                    };
                                    
                                    if let Some(series_entry) = series_entry {
                                        if !series_entry.instances.iter().any(|i| i.sop_instance_uid == stored_sop_instance_uid) {
                                            series_entry.instances.push(instance_hierarchy);
                                        }
                                    } else {
                                        let mut new_series = SeriesHierarchy {
                                            series_instance_uid: series_instance_uid.clone(),
                                            tags: series_tags.clone(),
                                            instances: Vec::new(),
                                        };
                                        new_series.instances.push(instance_hierarchy);
                                        study.series.push(new_series);
                                    }
                                }

                                // Ensure the sleep task is only created once for a study
                                {
                                    let store = STUDY_STORE.lock().await;
                                    let study_store_key = format!("{}:{}", project_id.unwrap_or("legacy"), study_instance_uid);
                                    if store.get(&study_store_key).is_some() {
                                        let study_instance_uid_clone = study_store_key;
                                        let on_study_completed_clone = Arc::clone(&on_study_completed);
                                        tokio::spawn(async move {
                                            sleep(study_timeout_duration).await;
                                            let mut store = STUDY_STORE.lock().await;
                                            if let Some(study) = store.remove(&study_instance_uid_clone) {
                                                let on_study_completed = on_study_completed_clone.lock().await;
                                                
                                                // Convert StudyHierarchy to StudyHierarchyData
                                                let series_data: Vec<SeriesHierarchyData> = study.series.into_iter().map(|s| {
                                                    let instances_data: Vec<InstanceHierarchyData> = s.instances.into_iter().map(|i| {
                                                        InstanceHierarchyData {
                                                            sop_instance_uid: i.sop_instance_uid,
                                                            sop_class_uid: i.sop_class_uid,
                                                            transfer_syntax_uid: i.transfer_syntax_uid,
                                                            file: i.file,
                                                            tags: i.tags,
                                                            frame_metadata: i.frame_metadata,
                                                        }
                                                    }).collect();
                                                    
                                                    SeriesHierarchyData {
                                                        series_instance_uid: s.series_instance_uid,
                                                        tags: s.tags,
                                                        instances: instances_data,
                                                    }
                                                }).collect();
                                                
                                                let study_hierarchy_data = StudyHierarchyData {
                                                    study_instance_uid: study.study_instance_uid,
                                                    tags: study.tags,
                                                    series: series_data,
                                                    project_id: study.project_id,
                                                    called_ae_title: study.called_ae_title,
                                                    calling_ae_title: study.calling_ae_title,
                                                    move_originator_ae_title: study.move_originator_ae_title,
                                                    move_originator_message_id: study.move_originator_message_id,
                                                };
                                                
                                                on_study_completed(study_hierarchy_data);
                                            }
                                        });
                                    }
                                }

                                send_cstore_response(&mut association, data_value.presentation_context_id,
                                    msgid, &sop_class_uid, &sop_instance_uid, 0x0000).await?;
                            }
                        }
                    }
                    Pdu::ReleaseRQ => {
                        association.send(&Pdu::ReleaseRP).await.unwrap_or_else(|e| {
                            warn!(
                                "Failed to send association release message to SCU: {}",
                                snafu::Report::from_error(e)
                            );
                        });
                        info!(
                            "Released association with {}",
                            association.peer_ae_title()
                        );
                        break;
                    }
                    Pdu::AbortRQ { source } => {
                        warn!("Aborted connection from: {:?}", source);
                        break;
                    }
                    _ => {}
                }
            }
            Err(err @ dicom_ul::association::Error::ReceivePdu { .. }) => {
                if verbose {
                    info!("{}", Report::from_error(err));
                } else {
                    info!("{}", err);
                }
                break;
            }
            Err(err) => {
                warn!("Unexpected error: {}", Report::from_error(err));
                break;
            }
        }
    }

    Ok(())
}





// StorageBackend trait and implementations for Filesystem and S3
#[async_trait]
pub trait StorageBackend: Send + Sync {
    async fn store_file(&self, path: &str, data: &[u8]) -> std::result::Result<(), Box<dyn std::error::Error>>;
}

pub struct FilesystemBackend {
    pub out_dir: String,
}

#[async_trait]
impl StorageBackend for FilesystemBackend {
    async fn store_file(&self, path: &str, data: &[u8]) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let full_path = std::path::Path::new(&self.out_dir).join(path);
        if let Some(parent) = full_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(full_path, data)?;
        Ok(())
    }
}

pub struct S3Backend {
    pub bucket: s3::bucket::Bucket,
}

#[async_trait]
impl StorageBackend for S3Backend {
    async fn store_file(&self, path: &str, data: &[u8]) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let key = path.replace("\\", "/");
        let bucket = self.bucket.clone();
        let data = data.to_vec();
        let s3_result = s3_put_object(&bucket, &key, &data).await;
        match s3_result {
            Ok(()) => Ok(()),
            Err(_e) => {
                error!("Failed to upload file to S3: {}", key);
                Err(format!("S3 upload failed: {}", key).into())
            }
        }
    }
}