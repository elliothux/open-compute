use crate::{
    DOCUMENT_FORMATS, DocumentErrorCode, DocumentParserError, InputHeader, MAX_DOCUMENT_BYTES,
    MAX_HEADER_BYTES, MAX_MARKDOWN_BYTES, MAX_OUTPUT_FRAME_BYTES, PARSER_CONTRACT_SHA256,
    PROTOCOL_VERSION, ParseOutput, ParseRequest, error, has_disallowed_control, sha256_hex,
    validate_metadata,
};
use base64::Engine as _;
use std::path::Path;

const MAGIC: &[u8; 4] = b"OCDP";
const PRELUDE_BYTES: usize = 14;

/// Encode one canonical OCDP v1 input frame, verifying the caller's digest against the body.
pub fn encode_input_frame(request: &ParseRequest) -> Result<Vec<u8>, DocumentParserError> {
    validate_input(&request.header, &request.body, true)?;
    encode_validated_input_frame(&request.header, &request.body)
}

/// Populate `content_sha256` from immutable `body` once and encode one canonical OCDP v1 input frame.
pub fn encode_new_input_frame(
    mut header: InputHeader,
    body: &[u8],
) -> Result<Vec<u8>, DocumentParserError> {
    header.content_sha256 = sha256_hex(body);
    validate_input(&header, body, false)?;
    encode_validated_input_frame(&header, body)
}

fn encode_validated_input_frame(
    header: &InputHeader,
    body: &[u8],
) -> Result<Vec<u8>, DocumentParserError> {
    let header_bytes =
        serde_json::to_vec(header).map_err(|_| error(DocumentErrorCode::InvalidRequest))?;
    if header_bytes.len() > MAX_HEADER_BYTES {
        return Err(error(DocumentErrorCode::DocumentLimitExceeded));
    }
    let mut output = Vec::with_capacity(PRELUDE_BYTES + header_bytes.len() + body.len());
    encode_prelude(&mut output, header_bytes.len(), body.len())?;
    output.extend_from_slice(&header_bytes);
    output.extend_from_slice(body);
    Ok(output)
}

/// Decode and fully validate one canonical OCDP v1 input frame.
pub fn decode_input_frame(frame: &[u8]) -> Result<ParseRequest, DocumentParserError> {
    let (header_length, body_length) = decode_prelude(frame)?;
    if header_length > MAX_HEADER_BYTES || body_length > MAX_DOCUMENT_BYTES {
        return Err(error(DocumentErrorCode::DocumentLimitExceeded));
    }
    let expected = PRELUDE_BYTES
        .checked_add(header_length)
        .and_then(|length| length.checked_add(body_length))
        .ok_or_else(|| error(DocumentErrorCode::InvalidFrame))?;
    if frame.len() != expected {
        return Err(error(DocumentErrorCode::InvalidFrame));
    }
    let header_bytes = &frame[PRELUDE_BYTES..PRELUDE_BYTES + header_length];
    let header: InputHeader =
        serde_json::from_slice(header_bytes).map_err(|_| error(DocumentErrorCode::InvalidFrame))?;
    let canonical =
        serde_json::to_vec(&header).map_err(|_| error(DocumentErrorCode::InvalidFrame))?;
    if canonical != header_bytes {
        return Err(error(DocumentErrorCode::InvalidFrame));
    }
    let body = frame[PRELUDE_BYTES + header_length..].to_vec();
    validate_input(&header, &body, true)?;
    Ok(ParseRequest { header, body })
}

/// Encode one canonical OCDP v1 output frame with an empty binary body.
pub fn encode_output_frame(output: &ParseOutput) -> Result<Vec<u8>, DocumentParserError> {
    validate_output(output, true)?;
    encode_validated_output_frame(output)
}

/// Encode one freshly generated immutable parser output without recomputing content digests.
pub(crate) fn encode_generated_output_frame(
    output: &ParseOutput,
) -> Result<Vec<u8>, DocumentParserError> {
    validate_output(output, false)?;
    encode_validated_output_frame(output)
}

fn encode_validated_output_frame(output: &ParseOutput) -> Result<Vec<u8>, DocumentParserError> {
    let json = serde_json::to_vec(output).map_err(|_| error(DocumentErrorCode::InvalidFrame))?;
    if json.len() > MAX_OUTPUT_FRAME_BYTES - PRELUDE_BYTES {
        return Err(error(DocumentErrorCode::DocumentLimitExceeded));
    }
    let mut frame = Vec::with_capacity(PRELUDE_BYTES + json.len());
    encode_prelude(&mut frame, json.len(), 0)?;
    frame.extend_from_slice(&json);
    Ok(frame)
}

/// Decode and independently validate one canonical OCDP v1 output frame.
pub fn decode_output_frame(frame: &[u8]) -> Result<ParseOutput, DocumentParserError> {
    if frame.len() > MAX_OUTPUT_FRAME_BYTES {
        return Err(error(DocumentErrorCode::DocumentLimitExceeded));
    }
    let (json_length, body_length) = decode_prelude(frame)?;
    if body_length != 0 || json_length > MAX_OUTPUT_FRAME_BYTES - PRELUDE_BYTES {
        return Err(error(DocumentErrorCode::InvalidFrame));
    }
    if frame.len() != PRELUDE_BYTES + json_length {
        return Err(error(DocumentErrorCode::InvalidFrame));
    }
    let json = &frame[PRELUDE_BYTES..];
    let output: ParseOutput =
        serde_json::from_slice(json).map_err(|_| error(DocumentErrorCode::InvalidFrame))?;
    if serde_json::to_vec(&output).map_err(|_| error(DocumentErrorCode::InvalidFrame))? != json {
        return Err(error(DocumentErrorCode::InvalidFrame));
    }
    validate_output(&output, true)?;
    Ok(output)
}

fn encode_prelude(
    output: &mut Vec<u8>,
    header_length: usize,
    body_length: usize,
) -> Result<(), DocumentParserError> {
    let header_length = u32::try_from(header_length)
        .map_err(|_| error(DocumentErrorCode::DocumentLimitExceeded))?;
    let body_length =
        u32::try_from(body_length).map_err(|_| error(DocumentErrorCode::DocumentLimitExceeded))?;
    output.extend_from_slice(MAGIC);
    output.extend_from_slice(&PROTOCOL_VERSION.to_be_bytes());
    output.extend_from_slice(&header_length.to_be_bytes());
    output.extend_from_slice(&body_length.to_be_bytes());
    Ok(())
}

fn decode_prelude(frame: &[u8]) -> Result<(usize, usize), DocumentParserError> {
    if frame.len() < PRELUDE_BYTES || &frame[..4] != MAGIC {
        return Err(error(DocumentErrorCode::InvalidFrame));
    }
    let version = u16::from_be_bytes([frame[4], frame[5]]);
    if version != PROTOCOL_VERSION {
        return Err(error(DocumentErrorCode::InvalidFrame));
    }
    let header_length = u32::from_be_bytes([frame[6], frame[7], frame[8], frame[9]]) as usize;
    let body_length = u32::from_be_bytes([frame[10], frame[11], frame[12], frame[13]]) as usize;
    Ok((header_length, body_length))
}

fn validate_input(
    header: &InputHeader,
    body: &[u8],
    verify_digest: bool,
) -> Result<(), DocumentParserError> {
    if header.request_id.is_empty()
        || header.request_id.len() > 128
        || !header.request_id.is_ascii()
        || header
            .request_id
            .bytes()
            .any(|byte| !(0x21..=0x7e).contains(&byte))
        || header.declared_content_type.is_empty()
        || header.declared_content_type.len() > 128
        || !header.declared_content_type.is_ascii()
        || header
            .declared_content_type
            .bytes()
            .any(|byte| byte.is_ascii_whitespace())
        || header.filename.is_empty()
        || header.filename.len() > 255
        || header.filename == "."
        || header.filename == ".."
        || header.filename.contains(['/', '\\'])
        || header.filename.chars().any(char::is_control)
    {
        return Err(error(DocumentErrorCode::InvalidRequest));
    }
    if header.max_input_bytes == 0
        || header.max_input_bytes > MAX_DOCUMENT_BYTES as u64
        || body.len() > usize::try_from(header.max_input_bytes).unwrap_or(usize::MAX)
    {
        return Err(error(DocumentErrorCode::DocumentLimitExceeded));
    }
    if header.tessdata_path.as_ref().is_some_and(|path| {
        path.len() > 4096
            || path.chars().any(char::is_control)
            || !Path::new(path).is_absolute()
            || Path::new(path)
                .components()
                .any(|component| matches!(component, std::path::Component::ParentDir))
    }) {
        return Err(error(DocumentErrorCode::InvalidRequest));
    }
    if header.vision_candidate_limit > 16 {
        return Err(error(DocumentErrorCode::InvalidRequest));
    }
    if !is_lower_hex_sha256(&header.content_sha256)
        || (verify_digest && sha256_hex(body) != header.content_sha256)
    {
        return Err(error(DocumentErrorCode::ContentDigestMismatch));
    }
    if header.parser_contract_sha256 != PARSER_CONTRACT_SHA256 {
        return Err(error(DocumentErrorCode::ParserContractMismatch));
    }
    if let Some(options) = &header.html_options {
        options.validate()?;
    }
    Ok(())
}

fn validate_output(output: &ParseOutput, verify_digests: bool) -> Result<(), DocumentParserError> {
    match output {
        ParseOutput::Success(success) => {
            if success.version != PROTOCOL_VERSION
                || success.parser_contract_sha256 != PARSER_CONTRACT_SHA256
                || !DOCUMENT_FORMATS.iter().any(|spec| {
                    spec.format == success.format
                        && spec.canonical_mime == success.detected_content_type
                })
            {
                return Err(error(DocumentErrorCode::ParserContractMismatch));
            }
            if success.markdown.len() > MAX_MARKDOWN_BYTES
                || has_disallowed_control(&success.markdown)
                || !is_lower_hex_sha256(&success.markdown_sha256)
                || (verify_digests
                    && sha256_hex(success.markdown.as_bytes()) != success.markdown_sha256)
            {
                return Err(error(DocumentErrorCode::InvalidFrame));
            }
            if success.warnings.len() > 64
                || success.warnings.iter().any(|warning| {
                    warning.is_empty()
                        || warning.len() > 128
                        || !warning
                            .bytes()
                            .all(|byte| byte.is_ascii_uppercase() || byte == b'_')
                })
            {
                return Err(error(DocumentErrorCode::InvalidFrame));
            }
            if success.sheet_names.as_ref().is_some_and(|names| {
                names.is_empty()
                    || names.len() > 256
                    || success.sheet_count != u32::try_from(names.len()).ok()
                    || names.iter().any(|name| {
                        name.is_empty() || name.len() > 4096 || has_disallowed_control(name)
                    })
            }) {
                return Err(error(DocumentErrorCode::InvalidFrame));
            }
            if success.vision_candidates.len() > 16 {
                return Err(error(DocumentErrorCode::InvalidFrame));
            }
            for candidate in &success.vision_candidates {
                if candidate.mime_type != "image/jpeg"
                    || candidate.width == 0
                    || candidate.height == 0
                    || candidate.width > 1280
                    || candidate.height > 720
                    || u64::from(candidate.width) * u64::from(candidate.height) > 921_600
                    || !is_lower_hex_sha256(&candidate.sha256)
                    || candidate
                        .source_page
                        .is_some_and(|page| page == 0 || page > 1_000)
                    || candidate
                        .ocr_confidence_milli
                        .is_some_and(|value| value > 100_000)
                {
                    return Err(error(DocumentErrorCode::InvalidFrame));
                }
                if verify_digests {
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(&candidate.data_base64)
                        .map_err(|_| error(DocumentErrorCode::InvalidFrame))?;
                    if bytes.len() > 1024 * 1024 || sha256_hex(&bytes) != candidate.sha256 {
                        return Err(error(DocumentErrorCode::InvalidFrame));
                    }
                }
            }
            validate_metadata(&success.metadata)?;
        }
        ParseOutput::Error(failure) => {
            if failure.version != PROTOCOL_VERSION
                || failure.parser_contract_sha256 != PARSER_CONTRACT_SHA256
            {
                return Err(error(DocumentErrorCode::ParserContractMismatch));
            }
            if failure.error.message != super::stable_message(failure.error.code) {
                return Err(error(DocumentErrorCode::InvalidFrame));
            }
        }
    }
    Ok(())
}

fn is_lower_hex_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(test)]
mod frame_tests {
    use super::*;
    use crate::{DocumentFormat, DocumentMetadata, ParseSuccess, ParsedContentKind};

    #[test]
    fn sender_reuses_digest_while_receiver_verifies_independently() {
        let body = b"hello parser frame";
        let header = InputHeader {
            request_id: "req-1".to_owned(),
            filename: "notes.txt".to_owned(),
            declared_content_type: "text/plain".to_owned(),
            content_sha256: String::new(),
            parser_contract_sha256: PARSER_CONTRACT_SHA256.to_owned(),
            max_input_bytes: 1024,
            tessdata_path: None,
            vision_candidate_limit: 0,
            html_options: None,
        };
        let mut frame = encode_new_input_frame(header, body).unwrap();
        let decoded = decode_input_frame(&frame).unwrap();
        assert_eq!(decoded.body, body);
        assert_eq!(decoded.header.content_sha256, sha256_hex(body));

        // Receiver independently catches a tampered body byte.
        *frame.last_mut().unwrap() ^= 0xff;
        assert_eq!(
            decode_input_frame(&frame).unwrap_err().code,
            DocumentErrorCode::ContentDigestMismatch
        );

        let markdown = "parsed output\n".to_owned();
        let mut output = ParseOutput::Success(Box::new(ParseSuccess {
            version: PROTOCOL_VERSION,
            parser_contract_sha256: PARSER_CONTRACT_SHA256.to_owned(),
            format: DocumentFormat::Text,
            detected_content_type: "text/plain".to_owned(),
            content_kind: ParsedContentKind::PlainText,
            markdown_sha256: sha256_hex(markdown.as_bytes()),
            markdown,
            metadata: DocumentMetadata::default(),
            warnings: Vec::new(),
            page_count: None,
            sheet_count: None,
            sheet_names: None,
            vision_candidates: Vec::new(),
        }));
        let encoded = encode_generated_output_frame(&output).unwrap();
        assert_eq!(decode_output_frame(&encoded).unwrap(), output);

        // Receiver independently rejects a tampered markdown digest even if encoded with trusted helper.
        if let ParseOutput::Success(success) = &mut output {
            success.markdown_sha256 = "0".repeat(64);
        }
        let tampered = encode_generated_output_frame(&output).unwrap();
        assert_eq!(
            decode_output_frame(&tampered).unwrap_err().code,
            DocumentErrorCode::InvalidFrame
        );
    }
}
