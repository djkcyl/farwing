fn main() {
    let directory = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    // libva-sys supplies the runtime loader and AVC types. Generate the two
    // additional codec interfaces directly from the system's libva headers.
    bindgen::Builder::default()
        .header_contents("decode.h", "#include <va/va.h>")
        .allowlist_type("VA(PictureHEVC|PictureParameterBufferHEVC|IQMatrixBufferHEVC|SliceParameterBufferHEVC|DecPictureParameterBufferAV1|SliceParameterBufferAV1)")
        .allowlist_var("VA_PICTURE_HEVC_.*")
        .derive_default(true)
        .generate_comments(false)
        .layout_tests(false)
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()))
        .generate()
        .expect("generate HEVC and AV1 VA-API definitions")
        .write_to_file(directory.join("va_decode.rs"))
        .expect("write VA-API definitions");
}
