use args::Args;
use clap::Parser;
use httprs::http::header::keep_alive;
use nix::unistd::getpid;
use std::cmp::min;
use std::io::{Read, Write};
use std::time::Duration;

use httprs::{
    Httprs,
    http::{
        handler::Handler,
        header::{HttpHeaderValue, content_type},
        request::HttpRequest,
        response::{HeaderSetter, HttpResponse},
        value::HttpResponseCode,
    },
    util::date::Date,
};

mod args;

struct SimpleHandler;

const BUF_SIZE: usize = 1024;

impl Handler for SimpleHandler {
    fn handle(&self, req: &mut HttpRequest, res: &mut HttpResponse) {
        res.set_response_code(HttpResponseCode::Ok);
        res.set_header(content_type(HttpHeaderValue::Str("text/plain")));

        if let Err(e) = writeln!(res, "Echo response") {
            log::error!("error {}", e);
        }

        if let Err(e) = writeln!(res, "{} {} {:?}", req.method(), req.path(), req.param()) {
            log::error!("error {}", e);
        }

        for (k, v) in req.header().iter() {
            if let Err(e) = writeln!(res, "{}: {}", k, v.join(";")) {
                log::error!("error {}", e);
            }
        }

        let mut req_body_len = req
            .header()
            .get("Content-Length")
            .unwrap_or(&vec!["0"])
            .first()
            .unwrap()
            .parse::<usize>()
            .unwrap();

        let mut body_buf = [0; BUF_SIZE];
        while req_body_len > 0 {
            match &req.read(&mut body_buf[0..min(req_body_len, BUF_SIZE)]) {
                Ok(readed) => {
                    let _ = res.write_all(&body_buf[0..*readed]);
                    req_body_len -= *readed;
                }
                Err(err) => {
                    res.set_response_code(HttpResponseCode::InternalServerError);
                    log::error!("read body error / {}", err);
                    log::error!(
                        "readed {:?}, {:?}",
                        req.header()
                            .get("Content-Length")
                            .unwrap_or(&vec!["0"])
                            .first()
                            .unwrap(),
                        String::from_utf8_lossy(&body_buf)
                    );
                    return;
                }
            }
        }

        res.set_header(keep_alive(HttpHeaderValue::Str("max=5, timeout=10")));
    }
}

fn main() {
    colog::basic_builder()
        .filter_level(log::LevelFilter::Info)
        .format(|f, record| {
            writeln!(
                f,
                "{} [{:>25}:{:4}] [{:>6}] [{}]\t{} {}",
                Date::from_system_time(std::time::SystemTime::now()).to_rfc1123(),
                record.file().unwrap_or(""),
                record.line().unwrap_or(0),
                getpid(),
                record.level(),
                record.target(),
                record.args()
            )
        })
        .write_style(env_logger::fmt::WriteStyle::Always)
        .init();

    let arg = Args::parse();
    log::info!("httprs: {:?}", arg);

    let timeout = Duration::from_millis(arg.timeout_ms);
    let server = Httprs {
        process_cnt: arg.worker,
        thread_cnt: 1,
        host: arg.host,
        port: arg.port,
        max_header_size: arg.max_header_size,
        read_timeout: timeout,
        write_timeout: timeout,
        handler: SimpleHandler,
        keepalive_sec: arg.keepalive_sec,
    };

    if let Err(err) = server.run() {
        log::error!("server error: {}", err);
    }
}
