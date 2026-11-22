pub mod naming;

pub use naming::{
    MAX_UNIT_NAME_LEN, NamingError, decode_instance, encode_instance, repo_from_unit_name,
    unit_list_pattern, unit_name, validate_template,
};
