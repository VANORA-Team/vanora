//! Compile the vendored libdatachannel stack with the C and C++ compiler that
//! already builds SQLite and QuickJS, so no target needs CMake or OpenSSL.
//!
//! The defines mirror the CMake files of each project for a build with data
//! channels only: no media, no WebSocket, libjuice for ICE and Mbed TLS for
//! DTLS.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

fn sources(directory: &Path, extension: &str) -> Vec<PathBuf> {
    let mut files: Vec<_> = fs::read_dir(directory)
        .unwrap_or_else(|error| panic!("{}: {error}", directory.display()))
        .map(|entry| entry.expect("vendored source").path())
        .filter(|path| path.extension().is_some_and(|found| found == extension))
        .collect();
    files.sort();
    files
}

fn main() {
    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").expect("manifest directory"));
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/shim.cpp");
    println!("cargo:rerun-if-changed=vendor");

    let vendor = root.join("vendor");
    let rtc = vendor.join("libdatachannel");
    let juice = vendor.join("libjuice");
    let sctp = vendor.join("usrsctp/usrsctplib");
    let tls = vendor.join("mbedtls");
    let target = |name: &str| env::var(name).unwrap_or_default();
    let os = target("CARGO_CFG_TARGET_OS");
    let msvc = target("CARGO_CFG_TARGET_ENV") == "msvc";

    let build = || {
        let mut build = cc::Build::new();
        // Warnings in vendored code are for its upstream projects.
        build
            .warnings(false)
            // libdatachannel's DTLS transport needs the declarations even
            // without media.
            .define("MBEDTLS_SSL_DTLS_SRTP", None);
        if msvc {
            build
                .define("WIN32_LEAN_AND_MEAN", None)
                .define("NOMINMAX", None)
                .define("_CRT_SECURE_NO_WARNINGS", None);
        }
        build
    };

    // Dependents come before their dependencies, for linkers that resolve
    // static libraries in order.
    let mut cpp = build();
    cpp.cpp(true)
        .std("c++17")
        .cpp_link_stdlib(None)
        .file(root.join("src/shim.cpp"))
        .files(sources(&rtc.join("src"), "cpp"))
        .files(sources(&rtc.join("src/impl"), "cpp"))
        .include(rtc.join("include"))
        .include(rtc.join("include/rtc"))
        .include(rtc.join("src"))
        .include(juice.join("include"))
        .include(&sctp)
        .include(vendor.join("plog/include"))
        .include(tls.join("include"))
        .define("RTC_STATIC", None)
        .define("RTC_EXPORTS", None)
        .define("RTC_ENABLE_WEBSOCKET", "0")
        .define("RTC_ENABLE_MEDIA", "0")
        .define("RTC_SYSTEM_JUICE", "0")
        .define("JUICE_STATIC", None)
        .define("USE_GNUTLS", "0")
        .define("USE_MBEDTLS", "1")
        .define("USE_NICE", "0");
    if msvc {
        cpp.flag("/EHsc").flag("/bigobj");
    }
    cpp.compile("vanora_rtc");

    build()
        .files(sources(&juice.join("src"), "c"))
        .include(juice.join("include"))
        .include(juice.join("include/juice"))
        .define("JUICE_STATIC", None)
        .define("JUICE_EXPORTS", None)
        .define("NO_SERVER", None)
        .define("USE_NETTLE", "0")
        .compile("vanora_juice");

    // Without INET and INET6 it takes packets from libdatachannel only. With
    // them it would also open raw SCTP sockets on every network interface of a
    // process that runs as root.
    let mut usrsctp = build();
    usrsctp
        .files(sources(&sctp, "c"))
        .files(sources(&sctp.join("netinet"), "c"))
        .files(sources(&sctp.join("netinet6"), "c"))
        .include(&sctp)
        .define("__Userspace__", None)
        .define("SCTP_SIMPLE_ALLOCATOR", None)
        .define("SCTP_PROCESS_LEVEL_LOCKS", None);
    // What its CMake file detects by compiling probes.
    let detected: &[&str] = match os.as_str() {
        "linux" | "android" => &[
            "_GNU_SOURCE",
            "HAVE_LINUX_IF_ADDR_H",
            "HAVE_LINUX_RTNETLINK_H",
        ],
        "macos" => &[
            "__APPLE_USE_RFC_2292",
            "HAVE_SA_LEN",
            "HAVE_SIN_LEN",
            "HAVE_SIN6_LEN",
            "HAVE_SCONN_LEN",
        ],
        _ => &[],
    };
    let unix: &[&str] = if os == "windows" {
        &[]
    } else {
        &[
            "HAVE_SYS_QUEUE_H",
            "HAVE_NETINET_IP_ICMP_H",
            "HAVE_NET_ROUTE_H",
            "HAVE_STDATOMIC_H",
        ]
    };
    for name in detected.iter().chain(unix) {
        usrsctp.define(name, None);
    }
    usrsctp.compile("vanora_usrsctp");

    build()
        .files(sources(&tls.join("library"), "c"))
        .include(tls.join("include"))
        .include(tls.join("library"))
        .compile("vanora_mbedtls");

    match os.as_str() {
        "windows" => {
            for library in ["ws2_32", "bcrypt", "iphlpapi"] {
                println!("cargo:rustc-link-lib={library}");
            }
        }
        "macos" => println!("cargo:rustc-link-lib=c++"),
        // Termux does not promise a libc++ of the same version.
        "android" => {
            println!("cargo:rustc-link-lib=c++_static");
            println!("cargo:rustc-link-lib=c++abi");
        }
        _ => link_libstdcxx(&cpp),
    }
}

/// Link libstdc++ into the binary where the compiler has the archive, so a
/// release runs on systems that do not install the shared library.
fn link_libstdcxx(build: &cc::Build) {
    let archive = Command::new(build.get_compiler().path())
        .arg("-print-file-name=libstdc++.a")
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|path| PathBuf::from(path.trim()));
    // The compiler repeats the bare name when it has no such file.
    match archive.as_deref().and_then(Path::parent) {
        Some(directory) if directory.is_absolute() => {
            println!("cargo:rustc-link-search=native={}", directory.display());
            println!("cargo:rustc-link-lib=static:-bundle=stdc++");
        }
        _ => println!("cargo:rustc-link-lib=stdc++"),
    }
}
