use args::Args;
use clap::Parser;
use httprs::server::tcp::TcpWorker;
use nix::unistd::getpid;
use std::cmp::min;
use std::io::{Read, Write};

use httprs::{
    http::{
        HeaderValue, Http1, Request, Response, StatusCode,
        handler::Handler,
        header::{CONTENT_LENGTH, CONTENT_TYPE},
        parse_query,
    },
    server::{Server, ServerArgs, ServerWorkerInfo},
    util::date::Date,
};

mod args;

struct SimpleHandler;

const BUF_SIZE: usize = 1024;

impl Handler for SimpleHandler {
    fn handle(&self, mut req: Request<Box<dyn Read + '_>>) -> Response<Vec<u8>> {
        let mut status = StatusCode::OK;
        let mut body = Vec::new();

        if let Err(e) = writeln!(body, "Echo response") {
            log::error!("error {}", e);
        }

        if let Err(e) = writeln!(
            body,
            "{} {} {:?}",
            req.method(),
            req.uri().path(),
            parse_query(req.uri().query())
        ) {
            log::error!("error {}", e);
        }

        for (k, v) in req.headers().iter() {
            if let Err(e) = writeln!(body, "{}: {}", k.as_str(), v.to_str().unwrap_or("")) {
                log::error!("error {}", e);
            }
        }

        let mut req_body_len = req
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);

        let mut body_buf = [0; BUF_SIZE];
        while req_body_len > 0 {
            match req
                .body_mut()
                .read(&mut body_buf[0..min(req_body_len, BUF_SIZE)])
            {
                Ok(0) => break,
                Ok(readed) => {
                    let _ = body.write_all(&body_buf[0..readed]);
                    req_body_len -= readed;
                }
                Err(err) => {
                    status = StatusCode::INTERNAL_SERVER_ERROR;
                    log::error!("read body error / {}", err);
                    log::error!(
                        "readed {:?}, {:?}",
                        req.headers().get(CONTENT_LENGTH),
                        String::from_utf8_lossy(&body_buf)
                    );
                    break;
                }
            }
        }

        Response::builder()
            .status(status)
            .header(CONTENT_TYPE, HeaderValue::from_static("text/plain"))
            .body(body)
            .expect("valid response")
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

    let processor = Http1::new(arg.max_header_size, SimpleHandler);
    let worker = TcpWorker::new(
        arg.timeout_ms,
        format!("{}:{}", arg.host, arg.port),
        &processor,
    );
    let worker_infos = vec![ServerWorkerInfo {
        worker_count: arg.worker,
        worker: &worker,
    }];

    let mut server = Server::new(ServerArgs {
        worker_infos: worker_infos,
        timeout_ms: arg.timeout_ms,
    });
    server.open_server();
}
