use std::{
    fs::OpenOptions,
    io::{ErrorKind, Write},
    path::Path,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{Engine, engine::general_purpose};
use sculith_auth::{
    jwt::Jwks,
    p384::{
        PublicKey,
        ecdsa::{
            Signature, SigningKey,
            signature::{Signer, Verifier},
        },
        pkcs8::{DecodePrivateKey, EncodePrivateKey, EncodePublicKey},
    },
};
use serde_json::{Value, json};

pub fn load_or_create_identity_key(path: &Path) -> std::io::Result<Arc<SigningKey>> {
    loop {
        match std::fs::read(path) {
            Ok(bytes) => {
                let key = SigningKey::from_pkcs8_der(&bytes).map_err(|error| {
                    std::io::Error::new(
                        ErrorKind::InvalidData,
                        format!("invalid NetherNet identity key: {error}"),
                    )
                })?;
                return Ok(Arc::new(key));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let key = loop {
                    let bytes = rand::random::<[u8; 48]>();
                    if let Ok(key) = SigningKey::from_slice(&bytes) {
                        break key;
                    }
                };
                let document = key
                    .to_pkcs8_der()
                    .map_err(|error| std::io::Error::other(error.to_string()))?;
                let mut options = OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600)
                };
                match options.open(path) {
                    Ok(mut file) => {
                        file.write_all(document.as_bytes())?;
                        file.sync_all()?;
                        return Ok(Arc::new(key));
                    }
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        }
    }
}

fn verify_and_strip_identity(
    offer: &str,
    oidc_verifier: Option<&(String, Jwks)>,
) -> Result<(String, PublicKey), String> {
    require_canonical_lines(offer)?;
    let identity = offer
        .lines()
        .find_map(|line| line.strip_prefix("a=identity:"))
        .ok_or_else(|| "SDP offer is missing its identity assertion".to_string())?;
    let identity = general_purpose::STANDARD
        .decode(identity)
        .map_err(|error| format!("invalid identity encoding: {error}"))?;
    let identity: Value = serde_json::from_slice(&identity)
        .map_err(|error| format!("invalid identity JSON: {error}"))?;
    let assertion = identity["assertion"]
        .as_str()
        .ok_or_else(|| "identity assertion is missing".to_string())?;
    let assertion: Value = serde_json::from_str(assertion)
        .map_err(|error| format!("invalid nested identity assertion: {error}"))?;
    let token = assertion["token"]
        .as_str()
        .ok_or_else(|| "identity token is missing".to_string())?;
    if let Some((issuer, keys)) = oidc_verifier {
        if identity["idp"]["protocol"] != "default"
            || identity["idp"]["domain"].as_str().is_none_or(str::is_empty)
        {
            return Err("invalid identity provider".to_string());
        }
        sculith_auth::jwt::verify_oidc_token(token, issuer, keys)
            .map_err(|error| format!("invalid GameServerToken: {error}"))?;
    } else {
        validate_token_expiration(token)?;
    }
    let public_key = sculith_auth::jwt::extract_cpk_from_token(token)
        .map_err(|error| format!("invalid identity public key: {error}"))?;
    let fingerprints = assertion["fingerprints"]
        .as_str()
        .ok_or_else(|| "fingerprint assertion is missing".to_string())?;
    verify_fingerprint_assertion(fingerprints, offer, &public_key)?;

    let mut stripped = offer
        .lines()
        .filter(|line| !line.starts_with("a=identity:"))
        .collect::<Vec<_>>()
        .join("\r\n");
    stripped.push_str("\r\n");
    Ok((stripped, public_key))
}

/// Rejects lines which WebRTC's SDP parser would read differently from [`str::lines`].
///
/// That parser skips a stray CR before a line and trims whitespace around its value. A
/// fingerprint written as `\ra=fingerprint:` or `a= fingerprint:` would pin DTLS without
/// being part of the signed payload.
fn require_canonical_lines(offer: &str) -> Result<(), String> {
    let canonical = offer.lines().all(|line| {
        !line.contains('\r')
            && !line
                .strip_prefix("a=")
                .is_some_and(|value| value.starts_with(char::is_whitespace))
    });
    canonical
        .then_some(())
        .ok_or_else(|| "SDP offer has malformed lines".to_string())
}

pub(super) fn authenticate_client_offer(
    offer: &str,
    require_identity: bool,
    oidc_verifier: Option<&(String, Jwks)>,
) -> Result<(String, Option<PublicKey>), String> {
    if offer.lines().any(|line| line.starts_with("a=identity:")) {
        let (offer, public_key) = verify_and_strip_identity(offer, oidc_verifier)?;
        return Ok((offer, Some(public_key)));
    }
    if require_identity {
        return Err("SDP offer is missing its identity assertion".to_string());
    }
    Ok((offer.to_owned(), None))
}

fn validate_token_expiration(token: &str) -> Result<(), String> {
    let payload = token
        .split('.')
        .nth(1)
        .ok_or_else(|| "malformed identity token".to_string())?;
    let payload = general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|error| format!("invalid identity token payload: {error}"))?;
    let payload: Value = serde_json::from_slice(&payload)
        .map_err(|error| format!("invalid identity token claims: {error}"))?;
    let expiration = payload["exp"]
        .as_i64()
        .ok_or_else(|| "identity token has no expiration".to_string())?;
    if expiration < unix_time() {
        return Err("identity token has expired".to_string());
    }
    Ok(())
}

fn verify_fingerprint_assertion(
    assertion: &str,
    sdp: &str,
    public_key: &PublicKey,
) -> Result<(), String> {
    let mut parts = assertion.split('.');
    let header = parts.next().ok_or_else(|| "malformed JWS".to_string())?;
    let detached = parts.next().ok_or_else(|| "malformed JWS".to_string())?;
    let signature = parts.next().ok_or_else(|| "malformed JWS".to_string())?;
    if !detached.is_empty() || parts.next().is_some() {
        return Err("fingerprint assertion is not a detached JWS".to_string());
    }
    let header_json = general_purpose::URL_SAFE_NO_PAD
        .decode(header)
        .map_err(|error| format!("invalid fingerprint header: {error}"))?;
    let header_json: Value = serde_json::from_slice(&header_json)
        .map_err(|error| format!("invalid fingerprint header: {error}"))?;
    if header_json["alg"] != "ES384" {
        return Err("fingerprint assertion must use ES384".to_string());
    }
    let payload = fingerprint_payload(sdp)?;
    let payload_b64 = general_purpose::URL_SAFE_NO_PAD.encode(payload);
    let signature = general_purpose::URL_SAFE_NO_PAD
        .decode(signature)
        .map_err(|error| format!("invalid fingerprint signature: {error}"))?;
    let signature = Signature::from_slice(&signature)
        .map_err(|error| format!("invalid ES384 signature: {error}"))?;
    let verifying_key = sculith_auth::p384::ecdsa::VerifyingKey::from(public_key);
    verifying_key
        .verify(format!("{header}.{payload_b64}").as_bytes(), &signature)
        .map_err(|_| "fingerprint signature verification failed".to_string())
}

pub(super) fn add_server_identity(sdp: &str, key: &SigningKey) -> Result<String, String> {
    let public_key = PublicKey::from(key.verifying_key());
    let public_der = public_key
        .to_public_key_der()
        .map_err(|error| error.to_string())?;
    let public_key = general_purpose::STANDARD.encode(public_der.as_bytes());
    let point = key.verifying_key().to_sec1_point(false);
    let (Some(x), Some(y)) = (point.x(), point.y()) else {
        return Err("NetherNet server identity has no public key coordinates".to_string());
    };
    // Bedrock pins the operator's JWK in the server token. The client's token
    // has a different encoding and still carries a base64 DER key.
    let cpk = json!({
        "kty": "EC",
        "crv": "P-384",
        "x": general_purpose::URL_SAFE_NO_PAD.encode(x),
        "y": general_purpose::URL_SAFE_NO_PAD.encode(y),
    });
    let now = unix_time();
    let token = sign_jws(
        key,
        &json!({"alg": "ES384", "x5u": public_key}),
        &json!({"exp": now + 60, "iat": now, "cpk": cpk}),
    )?;
    let fingerprints = sign_detached(key, fingerprint_payload(sdp)?);
    let assertion = serde_json::to_string(&json!({
        "fingerprints": fingerprints,
        "token": token,
    }))
    .map_err(|error| error.to_string())?;
    let identity = json!({
        "assertion": assertion,
        "idp": {"domain": "self", "protocol": "default"},
    });
    let identity = general_purpose::STANDARD
        .encode(serde_json::to_vec(&identity).map_err(|error| error.to_string())?);

    let marker = "m=application";
    let position = sdp
        .find(marker)
        .ok_or_else(|| "answer SDP has no application section".to_string())?;
    let mut answer = String::with_capacity(sdp.len() + identity.len() + 14);
    answer.push_str(&sdp[..position]);
    answer.push_str("a=identity:");
    answer.push_str(&identity);
    answer.push_str("\r\n");
    answer.push_str(&sdp[position..]);
    Ok(answer)
}

fn fingerprint_payload(sdp: &str) -> Result<Vec<u8>, String> {
    let fingerprints = sdp
        .lines()
        .filter_map(|line| line.strip_prefix("a=fingerprint:"))
        .map(|fingerprint| {
            let (algorithm, digest) = fingerprint
                .split_once(' ')
                .ok_or_else(|| "malformed DTLS fingerprint".to_string())?;
            Ok(json!({"algorithm": algorithm, "digest": digest}))
        })
        .collect::<Result<Vec<_>, String>>()?;
    if fingerprints.is_empty() {
        return Err("SDP has no DTLS fingerprint".to_string());
    }
    serde_json::to_vec(&json!({
        "fingerprint": fingerprints,
    }))
    .map_err(|error| error.to_string())
}

fn sign_jws(key: &SigningKey, header: &Value, payload: &Value) -> Result<String, String> {
    let header = general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(header).map_err(|error| error.to_string())?);
    let payload = general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(payload).map_err(|error| error.to_string())?);
    let input = format!("{header}.{payload}");
    let signature: Signature = key.sign(input.as_bytes());
    Ok(format!(
        "{input}.{}",
        general_purpose::URL_SAFE_NO_PAD.encode(signature.to_bytes())
    ))
}

fn sign_detached(key: &SigningKey, payload: Vec<u8>) -> String {
    let header = general_purpose::URL_SAFE_NO_PAD.encode(b"{\"alg\":\"ES384\"}");
    let payload = general_purpose::URL_SAFE_NO_PAD.encode(payload);
    let signature: Signature = key.sign(format!("{header}.{payload}").as_bytes());
    format!(
        "{header}..{}",
        general_purpose::URL_SAFE_NO_PAD.encode(signature.to_bytes())
    )
}

fn unix_time() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_identity_uses_a_verifiable_p384_jwk() {
        let key = SigningKey::from_slice(&[7; 48]).unwrap();
        let sdp = "v=0\r\nt=0 0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=fingerprint:sha-256 AA:BB\r\n";
        let answer = add_server_identity(sdp, &key).unwrap();
        let encoded = answer
            .lines()
            .find_map(|line| line.strip_prefix("a=identity:"))
            .unwrap();
        let identity: Value =
            serde_json::from_slice(&general_purpose::STANDARD.decode(encoded).unwrap()).unwrap();
        let assertion: Value =
            serde_json::from_str(identity["assertion"].as_str().unwrap()).unwrap();
        let (input, signature) = assertion["token"]
            .as_str()
            .unwrap()
            .rsplit_once('.')
            .unwrap();
        let (_, encoded_claims) = input.split_once('.').unwrap();
        let claims: Value = serde_json::from_slice(
            &general_purpose::URL_SAFE_NO_PAD
                .decode(encoded_claims)
                .unwrap(),
        )
        .unwrap();
        let jwk = &claims["cpk"];
        assert_eq!(jwk["kty"], "EC");
        assert_eq!(jwk["crv"], "P-384");
        let x = general_purpose::URL_SAFE_NO_PAD
            .decode(jwk["x"].as_str().unwrap())
            .unwrap();
        let y = general_purpose::URL_SAFE_NO_PAD
            .decode(jwk["y"].as_str().unwrap())
            .unwrap();
        assert_eq!((x.len(), y.len()), (48, 48));
        let mut point = vec![4];
        point.extend(x);
        point.extend(y);
        let public_key = PublicKey::from_sec1_bytes(&point).unwrap();
        assert_eq!(public_key, PublicKey::from(key.verifying_key()));
        let signature =
            Signature::from_slice(&general_purpose::URL_SAFE_NO_PAD.decode(signature).unwrap())
                .unwrap();
        sculith_auth::p384::ecdsa::VerifyingKey::from(public_key)
            .verify(input.as_bytes(), &signature)
            .unwrap();
        verify_fingerprint_assertion(
            assertion["fingerprints"].as_str().unwrap(),
            &answer,
            &public_key,
        )
        .unwrap();
    }

    #[test]
    fn fingerprint_payload_contains_every_sdp_fingerprint() {
        let sdp = "v=0\r\na=fingerprint:sha-256 AA:BB\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=fingerprint:sha-384 CC:DD\r\n";
        assert_eq!(
            fingerprint_payload(sdp).unwrap(),
            br#"{"fingerprint":[{"algorithm":"sha-256","digest":"AA:BB"},{"algorithm":"sha-384","digest":"CC:DD"}]}"#,
        );
    }

    #[test]
    fn configured_oidc_validation_rejects_untrusted_identity_tokens() {
        let key = SigningKey::from_slice(&[7; 48]).unwrap();
        let sdp = "v=0\r\nt=0 0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=fingerprint:sha-256 AA:BB\r\n";
        let answer = add_server_identity(sdp, &key).unwrap();
        let verifier = (
            "https://issuer.example".to_string(),
            Jwks { keys: Vec::new() },
        );
        assert!(verify_and_strip_identity(&answer, Some(&verifier)).is_err());
    }

    #[test]
    fn offline_mode_accepts_an_unverified_identity_provider() {
        let key = SigningKey::from_slice(&[7; 48]).unwrap();
        let sdp = "v=0\r\nt=0 0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=fingerprint:sha-256 AA:BB\r\n";
        let answer = add_server_identity(sdp, &key).unwrap();
        let encoded = answer
            .lines()
            .find_map(|line| line.strip_prefix("a=identity:"))
            .unwrap();
        let mut identity: Value =
            serde_json::from_slice(&general_purpose::STANDARD.decode(encoded).unwrap()).unwrap();
        identity["idp"] = json!({"domain": "", "protocol": "offline"});
        let mut assertion: Value =
            serde_json::from_str(identity["assertion"].as_str().unwrap()).unwrap();
        let public_key = PublicKey::from(key.verifying_key())
            .to_public_key_der()
            .unwrap();
        assertion["token"] = json!(sign_jws(
            &key, &json!({"alg": "ES384"}),
            &json!({"exp": unix_time() + 60, "cpk": general_purpose::STANDARD.encode(public_key.as_bytes())}),
        ).unwrap());
        identity["assertion"] = json!(assertion.to_string());
        let offline_identity =
            general_purpose::STANDARD.encode(serde_json::to_vec(&identity).unwrap());
        let offer = answer.replace(encoded, &offline_identity);

        verify_and_strip_identity(&offer, None).unwrap();
        let verifier = (
            "https://issuer.example".to_string(),
            Jwks { keys: Vec::new() },
        );
        assert_eq!(
            verify_and_strip_identity(&offer, Some(&verifier)).unwrap_err(),
            "invalid identity provider"
        );
    }

    #[test]
    fn offline_mode_accepts_an_offer_without_identity() {
        let offer = "v=0\r\nt=0 0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n";
        let (offer, public_key) = authenticate_client_offer(offer, false, None).unwrap();
        assert_eq!(
            offer,
            "v=0\r\nt=0 0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n"
        );
        assert!(public_key.is_none());
    }

    #[test]
    fn online_mode_rejects_an_offer_without_identity() {
        let error = authenticate_client_offer("v=0\r\n", true, None).unwrap_err();
        assert_eq!(error, "SDP offer is missing its identity assertion");
    }

    #[test]
    fn signed_offers_cannot_hide_another_fingerprint_from_the_verifier()
    -> Result<(), Box<dyn std::error::Error>> {
        let key = SigningKey::from_slice(&[7; 48])?;
        let sdp = "v=0\r\no=- 1 1 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=fingerprint:sha-256 AA:BB\r\n";
        let mut signed = add_server_identity(sdp, &key)?;
        // Client tokens carry the key as DER instead of the server's JWK.
        let encoded = signed
            .lines()
            .find_map(|line| line.strip_prefix("a=identity:"))
            .ok_or("missing identity")?
            .to_string();
        let mut identity: Value =
            serde_json::from_slice(&general_purpose::STANDARD.decode(&encoded)?)?;
        let mut assertion: Value =
            serde_json::from_str(identity["assertion"].as_str().ok_or("missing assertion")?)?;
        let der = PublicKey::from(key.verifying_key()).to_public_key_der()?;
        assertion["token"] = json!(sign_jws(
            &key,
            &json!({"alg": "ES384"}),
            &json!({"exp": unix_time() + 60, "cpk": general_purpose::STANDARD.encode(der.as_bytes())}),
        )?);
        identity["assertion"] = json!(assertion.to_string());
        signed = signed.replace(
            &encoded,
            &general_purpose::STANDARD.encode(serde_json::to_vec(&identity)?),
        );
        assert!(authenticate_client_offer(&signed, true, None).is_ok());

        for hidden in [
            "\ra=fingerprint:sha-256 EE:EE",
            "a= fingerprint:sha-256 EE:EE",
        ] {
            let tampered = signed.replace(
                "a=fingerprint:sha-256 AA:BB",
                &format!("{hidden}\r\na=fingerprint:sha-256 AA:BB"),
            );
            assert_eq!(
                authenticate_client_offer(&tampered, true, None).unwrap_err(),
                "SDP offer has malformed lines"
            );
        }
        Ok(())
    }
}
