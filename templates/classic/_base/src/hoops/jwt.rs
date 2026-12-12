use anyhow::Result;
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Validation, decode};
use salvo::jwt_auth::{ConstDecoder, CookieFinder, HeaderFinder, QueryFinder};
use salvo::prelude::*;
use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime};

use crate::config::{self, JwtConfig};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct JwtClaims {
    uid: String,
    exp: i64,
}

pub fn auth_hoop(config: &JwtConfig) -> JwtAuth<JwtClaims, ConstDecoder> {
    JwtAuth::new(
        ConstDecoder::from_secret(config.secret.as_bytes()).expect("JWT secret must be valid"),
    )
    .finders(vec![
        Box::new(HeaderFinder::new()),
        Box::new(QueryFinder::new("token")),
        Box::new(CookieFinder::new("jwt_token")),
    ])
    .force_passed(false)
}

pub fn get_token(uid: impl Into<String>) -> Result<(String, i64)> {
    let exp = OffsetDateTime::now_utc() + Duration::seconds(config::get().jwt.expiry);
    let claim = JwtClaims {
        uid: uid.into(),
        exp: exp.unix_timestamp(),
    };
    let token: String = jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &claim,
        &EncodingKey::from_secret(config::get().jwt.secret.as_bytes())?,
    )?;
    Ok((token, exp.unix_timestamp()))
}

#[allow(dead_code)]
pub fn decode_token(token: &str) -> bool {
    let validation = Validation::new(Algorithm::HS256);
    let Ok(key) = DecodingKey::from_secret(config::get().jwt.secret.as_bytes()) else {
        return false;
    };
    decode::<JwtClaims>(token, &key, &validation).is_ok()
}
