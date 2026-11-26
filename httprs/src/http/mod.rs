use std::{
    collections::HashMap,
    fmt::{Display, Formatter},
    io::{BufRead, BufReader, BufWriter, Cursor, Read, Write},
    net::{SocketAddr, TcpStream},
    time::SystemTime,
use ::http::header::{
    CONNECTION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, DATE, SERVER,
};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};

pub use ::http::{
    HeaderMap, HeaderName, HeaderValue, Method, Request, Response, StatusCode, Uri,
    Version, header,
    ,
};

use crate::{
    http::handler::Handler,
    server::{
        self,
        Error::{IoFail, ParseFail},
        tcp::{KeepAlive, Process, ProcessResult},
    },
    util::date::Date,
};

pub mod handler;

const LINE_END: &str = "\r\n";
const KV_SEP: &str = ": ";

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum Error {
    ParseFail(String),
    ReadFail(String),
    WriteFail(String),
    BadRequest(SocketAddr, &'static str),
}

impl Display for Error {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::ParseFail(m) => write!(f, "HttpError: [parse fail] {}", m),
            Error::ReadFail(m) => write!(f, "HttpError: [read fail] {}", m),
            Error::WriteFail(m) => write!(f, "HttpError: [write fail] {}", m),
            Error::BadRequest(remote, msg) => {
                write!(f, "HttpError: [bad request] {} {}", remote, msg)
            }
        }
    }
}

impl std::error::Error for Error {}

pub fn parse_query(query: Option<&str>) -> HashMap<&str, Vec<&str>> {
    let mut map: HashMap<&str, Vec<&str>> = HashMap::new();
    let Some(query) = query else {
        return map;
    };

    for s in query.split('&').filter(|p| !p.is_empty()) {
        let (key, val) = match s.find('=') {
            Some(idx) => (&s[..idx], &s[idx + 1..]),
            None => (s, "true"),
        };
        map.entry(key).or_default().push(val);
    }

    map
}

fn version_str(version: Version) -> &'static str {
    match version {
        Version::HTTP_09 => "HTTP/0.9",
        Version::HTTP_10 => "HTTP/1.0",
        Version::HTTP_11 => "HTTP/1.1",
        Version::HTTP_2 => "HTTP/2.0",
        Version::HTTP_3 => "HTTP/3.0",
        _ => "HTTP/1.1",
    }
}

fn write_response<W: Write>(
    response: Response<Vec<u8>>,
    header_only: bool,
    writer: &mut W,
) -> std::io::Result<usize> {
    let (mut parts, mut body) = response.into_parts();

    if parts
        .headers
        .get(CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("gzip"))
    {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&body)?;
        body = encoder.finish()?;
    }

    let body_len = body.len();
    parts
        .headers
        .insert(CONTENT_LENGTH, HeaderValue::from(body_len));
    let date_str = Date::from(SystemTime::now()).to_rfc1123();
    parts.headers.insert(
        DATE,
        HeaderValue::from_str(&date_str).expect("valid RFC1123 date header"),
    );

    let mut buf_writer = BufWriter::with_capacity(1 << 15, writer);
    let status = parts.status;
    let status_line = format!(
        "{} {} {}{}",
        version_str(parts.version),
        status.as_str(),
        status.canonical_reason().unwrap_or(""),
        LINE_END
    );
    buf_writer.write_all(status_line.as_bytes())?;
    let mut written = status_line.len();

    for (name, value) in parts.headers.iter() {
        log::trace!(
            "<< {}: {}",
            name.as_str(),
            value.to_str().unwrap_or("<binary>")
        );
        buf_writer.write_all(name.as_str().as_bytes())?;
        buf_writer.write_all(KV_SEP.as_bytes())?;
        buf_writer.write_all(value.as_bytes())?;
        buf_writer.write_all(LINE_END.as_bytes())?;
        written += name.as_str().len() + KV_SEP.len() + value.as_bytes().len() + LINE_END.len();
    }

    buf_writer.write_all(LINE_END.as_bytes())?;
    written += LINE_END.len();

    if header_only {
        buf_writer.flush()?;
        return Ok(written);
    }

    buf_writer.write_all(&body)?;
    buf_writer.flush()?;
    Ok(written + body.len())
}

pub struct Http1<T: Handler> {
    max_header_length: usize,
    handler: T,
}

impl<T> Process for Http1<T>
where
    T: Handler,
{
    fn process(
        &self,
        stream: &TcpStream,
        client_addr: &std::net::SocketAddr,
    ) -> Result<ProcessResult, server::Error> {
        let mut reader: Box<dyn Read> = Box::new(stream);
        let mut writer = stream;

        let read_header_res = self.read_header(client_addr, &mut reader);
        if let Err(e) = read_header_res {
            self.error_response_for_invalid_request(&mut writer);
            return Err(IoFail(
                KeepAlive::Close,
                format!("Read header failed: ({})", e),
            ));
        }
        let (header_readed, headers) = read_header_res.unwrap();

        let init_request_res =
            self.init_request(client_addr, &headers.lines, headers.remain, reader);
        if let Err(e) = init_request_res {
            self.error_response_for_invalid_request(&mut writer);
            return Err(ParseFail(KeepAlive::Close, e.to_string()));
        }

        let request = init_request_res.unwrap();
        let req_version = request.version();
        let header_only = *request.method() == Method::HEAD;

        let mut response = self.handler.handle(request);
        *response.version_mut() = req_version;
        response
            .headers_mut()
            .entry(SERVER)
            .or_insert_with(|| HeaderValue::from_static("httprs"));
        response
            .headers_mut()
            .insert(CONNECTION, HeaderValue::from_static("close"));

        let written = write_response(response, header_only, &mut writer)
            .map_err(|e| IoFail(KeepAlive::Close, e.to_string()))?;

        Ok(ProcessResult {
            readed: header_readed,
            written,
            keep_alive: KeepAlive::Close,
        })
    }

    fn name(&self) -> String {
        "http".to_string()
    }
}

fn parse_version(s: &str) -> Option<Version> {
    if s.eq_ignore_ascii_case("http/1.0") {
        Some(Version::HTTP_10)
    } else if s.eq_ignore_ascii_case("http/1.1") {
        Some(Version::HTTP_11)
    } else {
        None
    }
}

impl<T> Http1<T>
where
    T: Handler,
{
    pub fn new(max_header_length: usize, handler: T) -> Self {
        Http1 {
            max_header_length,
            handler,
        }
    }

    fn read_header<'a>(
        &self,
        client_addr: &SocketAddr,
        reader: &mut Box<dyn Read + 'a>,
    ) -> Result<(usize, ReadHeaderResult), Error> {
        let mut lines = vec![];
        let mut readed = 0;
        let mut reader = BufReader::new(reader);
        loop {
            let mut buf = String::new();
            let result = reader.read_line(&mut buf);
            if let Err(err) = result {
                return Err(Error::ReadFail(format!("{}", err)));
            }
            readed += result.unwrap();

            if readed > self.max_header_length {
                return Err(Error::BadRequest(
                    *client_addr,
                    "header size limit exceed",
                ));
            }

            // head end
            if buf == "\r\n" {
                break;
            }

            if !buf.ends_with("\r\n") {
                return Err(Error::ParseFail(format!("Invalid heaader {}", buf)));
            }

            log::trace!("<< {}", buf);

            lines.push(buf);
        }

        if readed == 0 {
            return Err(Error::ReadFail("EOF".to_string()));
        }

        let remain = Cursor::new(reader.buffer().to_vec());
        Ok((readed, ReadHeaderResult { lines, remain }))
    }

    /**
     * Read header part of HTTP request
     */
    fn init_request<'a>(
        &self,
        client_addr: &SocketAddr,
        lines: &[String],
        remain: Cursor<Vec<u8>>,
        reader: Box<dyn Read + 'a>,
    ) -> Result<Request<Box<dyn Read + 'a>>, Error> {
        let first_line = lines
            .first()
            .ok_or_else(|| Error::ParseFail("empty request".to_string()))?;
        let buf = first_line.trim();
        let mut req_line = buf.split(' ');

        let method_str = req_line
            .next()
            .ok_or_else(|| Error::ParseFail(format!("invalid request line: {}", buf)))?;
        let uri_str = req_line
            .next()
            .ok_or_else(|| Error::ParseFail(format!("invalid request line: {}", buf)))?;
        let version_str = req_line
            .next()
            .ok_or_else(|| Error::ParseFail(format!("invalid request line: {}", buf)))?;

        let method = Method::from_bytes(method_str.as_bytes())
            .map_err(|e| Error::ParseFail(format!("invalid method: {}", e)))?;
        let uri: Uri = uri_str
            .parse()
            .map_err(|e| Error::ParseFail(format!("invalid uri: {}", e)))?;
        let version = parse_version(version_str)
            .ok_or_else(|| Error::ParseFail(format!("invalid http version: {}", version_str)))?;

        let headers = self.init_header(lines)?;
        let is_gzip = headers
            .get(CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("gzip"));

        let body_reader = BodyReader { remain, reader };
        let body_reader: Box<dyn Read + 'a> = if is_gzip {
            Box::new(GzDecoder::new(body_reader))
        } else {
            Box::new(body_reader)
        };

        let mut request = Request::new(body_reader);
        *request.method_mut() = method;
        *request.uri_mut() = uri;
        *request.version_mut() = version;
        *request.headers_mut() = headers;
        request.extensions_mut().insert(*client_addr);

        Ok(request)
    }

    fn init_header(&self, lines: &[String]) -> Result<HeaderMap, Error> {
        let mut header_map = HeaderMap::new();
        for line in &lines[1..] {
            let trimmed = line.trim();
            let div_idx = trimmed
                .find(':')
                .ok_or_else(|| Error::ParseFail(format!("invalid header line: {}", trimmed)))?;
            let (key, value) = trimmed.split_at(div_idx);
            let name = HeaderName::from_bytes(key.trim().as_bytes())
                .map_err(|e| Error::ParseFail(format!("invalid header name: {}", e)))?;
            let val = HeaderValue::from_str(value[1..].trim())
                .map_err(|e| Error::ParseFail(format!("invalid header value: {}", e)))?;
            header_map.append(name, val);
        }

        Ok(header_map)
    }

    fn error_response_for_invalid_request<W: Write>(&self, writer: &mut W) {
        let mut response = Response::new(b"Invalid request".to_vec());
        *response.version_mut() = Version::HTTP_10;
        *response.status_mut() = StatusCode::BAD_REQUEST;
        response
            .headers_mut()
            .insert(SERVER, HeaderValue::from_static("httprs"));
        response
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
        let _ = write_response(response, false, writer);
    }
}

// the result of reading header
// lines: header lines
// remain: remain bytes from stream after reading header
struct ReadHeaderResult {
    lines: Vec<String>,
    remain: Cursor<Vec<u8>>,
}

// the Http body reader
// It reads residual bytes after reading header and also read stream
struct BodyReader<'a> {
    remain: Cursor<Vec<u8>>,
    reader: Box<dyn Read + 'a>,
}

impl<'a> Read for BodyReader<'a> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let remain_len = self.remain.get_ref().len() - self.remain.position() as usize;
        log::trace!(
            "read body buf: {} bytes, remain: {} bytes",
            buf.len(),
            remain_len
        );
        if remain_len > 0 {
            // if buffer size is less than remain length, read bytes as much as buffer size
            if buf.len() <= remain_len {
                return self.remain.read(buf);
            }

            // but if buffer size is more then remain length
            // then read all remain bytes and also read stream
            let read_len = self.remain.read(buf)?;
            let stream_res = self.reader.read(&mut buf[read_len..]);
            match stream_res {
                Ok(stream_len) => {
                    return Ok(read_len + stream_len);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    return Ok(read_len);
                }
                Err(e) => {
                    return Err(e);
                }
            }
        }

        self.reader.read(buf)
    }
}

#[cfg(test)]
mod test {
    use std::io::{Cursor, Read, Write};
    use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};

    use ::http::header::{CONTENT_ENCODING, CONTENT_TYPE};
    use flate2::{Compression, read::GzDecoder, write::GzEncoder};

    use crate::http::{
        BodyReader, HeaderValue, Http1, Method, Request, Response, StatusCode, Uri, Version,
        parse_query, write_response,
    };
    use crate::server::tcp::Process;

    #[test]
    fn test_parse_url() {
        let uri: Uri = "/test?asdf=asdf&asdf=fdsa".parse().unwrap();
        let param = parse_query(uri.query());

        assert_eq!(uri.path(), "/test");
        assert_eq!(param.get("asdf"), Some(&vec!["asdf", "fdsa"]));
    }

    #[test]
    fn test_no_param() {
        let uri: Uri = "/test".parse().unwrap();
        let param = parse_query(uri.query());

        assert_eq!(uri.path(), "/test");
        assert!(param.is_empty());
    }

    #[test]
    fn test_body_reader() {
        let mut reader = BodyReader {
            remain: Cursor::new(vec![1, 2, 3]),
            reader: Box::new(Cursor::new(vec![4, 5, 6])),
        };
        let mut buf = [0; 3];
        assert_eq!(reader.read(&mut buf).unwrap(), 3);
        assert_eq!(buf, [1, 2, 3]);
        assert_eq!(reader.read(&mut buf).unwrap(), 3);
        assert_eq!(buf, [4, 5, 6]);
    }

    struct DummyHandler;
    impl crate::http::handler::Handler for DummyHandler {
        fn handle(&self, _req: Request<Box<dyn Read + '_>>) -> Response<Vec<u8>> {
            Response::new(Vec::new())
        }
    }

    #[test]
    fn test_read_header() {
        let http1 = Http1::new(1024, &DummyHandler);
        let client_addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();

        let header_data = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\nBody";
        let mut reader: Box<dyn std::io::Read> =
            Box::new(std::io::Cursor::new(header_data.to_vec()));

        let result = http1.read_header(&client_addr, &mut reader);
        assert!(result.is_ok());

        let (_readed, header_res) = result.unwrap();
        assert_eq!(header_res.lines.len(), 2);
        assert_eq!(header_res.lines[0], "GET / HTTP/1.1\r\n");
        assert_eq!(header_res.lines[1], "Host: localhost\r\n");

        let remain = header_res.remain.into_inner();
        assert_eq!(remain, b"Body");
    }

    #[test]
    fn test_read_header_limit_exceed() {
        let http1 = Http1::new(10, &DummyHandler);
        let client_addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();

        let header_data = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\nBody";
        let mut reader: Box<dyn std::io::Read> =
            Box::new(std::io::Cursor::new(header_data.to_vec()));

        let result = http1.read_header(&client_addr, &mut reader);
        assert!(result.is_err());
    }

    #[test]
    fn test_read_header_invalid_header_line() {
        let http1 = Http1::new(1024, &DummyHandler);
        let client_addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();

        let header_data = b"GET / HTTP/1.1\r\nHost: localhost\n\nBody";
        let mut reader: Box<dyn std::io::Read> =
            Box::new(std::io::Cursor::new(header_data.to_vec()));

        let result = http1.read_header(&client_addr, &mut reader);
        assert!(result.is_err());
    }

    #[test]
    fn test_init_request_valid_and_gzip() {
        let http1 = Http1::new(1024, &DummyHandler);
        let client_addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();

        let lines = vec![
            "POST /items?tag=a&tag=b&flag HTTP/1.1\r\n".to_string(),
            "Host: localhost\r\n".to_string(),
            "X-Test: first\r\n".to_string(),
            "X-Test: second\r\n".to_string(),
            "Content-Encoding: GZIP\r\n".to_string(),
        ];

        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(b"compressed payload").unwrap();
        let compressed = encoder.finish().unwrap();

        let mut req = http1
            .init_request(
                &client_addr,
                &lines,
                Cursor::new(compressed),
                Box::new(Cursor::new(Vec::<u8>::new())),
            )
            .unwrap();

        assert_eq!(req.method(), &Method::POST);
        assert_eq!(req.version(), Version::HTTP_11);
        assert_eq!(req.uri().path(), "/items");
        assert_eq!(req.uri().query(), Some("tag=a&tag=b&flag"));
        assert_eq!(req.extensions().get::<SocketAddr>(), Some(&client_addr));

        let params = parse_query(req.uri().query());
        assert_eq!(params.get("tag"), Some(&vec!["a", "b"]));
        assert_eq!(params.get("flag"), Some(&vec!["true"]));

        let x_tests: Vec<&str> = req
            .headers()
            .get_all("x-test")
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(x_tests, vec!["first", "second"]);

        let mut body = String::new();
        req.body_mut().read_to_string(&mut body).unwrap();
        assert_eq!(body, "compressed payload");
    }

    #[test]
    fn test_init_request_invalid() {
        let http1 = Http1::new(1024, &DummyHandler);
        let client_addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();

        let cases = vec![
            vec![],
            vec!["GET / HTTP/2.0\r\n".to_string()],
            vec!["GET http://[::1 HTTP/1.1\r\n".to_string()],
            vec![
                "GET / HTTP/1.1\r\n".to_string(),
                "InvalidHeaderWithoutColon\r\n".to_string(),
            ],
        ];

        for lines in cases {
            let res = http1.init_request(
                &client_addr,
                &lines,
                Cursor::new(Vec::new()),
                Box::new(Cursor::new(Vec::<u8>::new())),
            );
            assert!(res.is_err());
        }
    }

    #[test]
    fn test_gzip_encoding_and_decoding() {
        let mut output_buffer = Vec::new();
        let test_data = b"Hello, this is a test message for gzip encoding!";

        let mut response = Response::new(test_data.to_vec());
        *response.version_mut() = Version::HTTP_10;
        response
            .headers_mut()
            .insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));

        write_response(response, false, &mut output_buffer).unwrap();

        let output_str = String::from_utf8_lossy(&output_buffer);
        let parts: Vec<&str> = output_str.split("\r\n\r\n").collect();

        assert!(parts[0].contains("content-encoding: gzip"));

        let body_start = parts[0].len() + 4;
        let compressed_body = &output_buffer[body_start..];

        let mut decoder = GzDecoder::new(compressed_body);
        let mut decoded = Vec::new();
        decoder.read_to_end(&mut decoded).unwrap();

        assert_eq!(decoded, test_data);
    }

    #[test]
    fn test_no_gzip_encoding() {
        let mut output_buffer = Vec::new();
        let test_data = b"Hello, this is a plain text message!";

        let mut response = Response::new(test_data.to_vec());
        *response.version_mut() = Version::HTTP_10;

        write_response(response, false, &mut output_buffer).unwrap();

        let output_str = String::from_utf8_lossy(&output_buffer);
        let parts: Vec<&str> = output_str.split("\r\n\r\n").collect();

        assert!(!parts[0].to_ascii_lowercase().contains("content-encoding"));

        let body_start = parts[0].len() + 4;
        let body = &output_buffer[body_start..];

        assert_eq!(body, test_data);
    }

    #[test]
    fn test_gzip_with_large_data() {
        let mut output_buffer = Vec::new();
        let test_data = "This is a repeating message! ".repeat(100);

        let mut response = Response::new(test_data.as_bytes().to_vec());
        *response.version_mut() = Version::HTTP_10;
        response
            .headers_mut()
            .insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));

        write_response(response, false, &mut output_buffer).unwrap();

        let output_str = String::from_utf8_lossy(&output_buffer);
        let parts: Vec<&str> = output_str.split("\r\n\r\n").collect();
        let body_start = parts[0].len() + 4;
        let compressed_size = output_buffer.len() - body_start;

        assert!(compressed_size < test_data.len());

        let compressed_body = &output_buffer[body_start..];
        let mut decoder = GzDecoder::new(compressed_body);
        let mut decoded = String::new();
        decoder.read_to_string(&mut decoded).unwrap();

        assert_eq!(decoded, test_data);
    }

    #[test]
    fn test_status_line_and_head_header_only() {
        let mut output_buffer = Vec::new();
        let body = b"body should not be sent";

        let mut response = Response::new(body.to_vec());
        *response.version_mut() = Version::HTTP_11;
        *response.status_mut() = StatusCode::NOT_FOUND;

        let written = write_response(response, true, &mut output_buffer).unwrap();

        let output_str = String::from_utf8_lossy(&output_buffer);
        assert!(output_str.starts_with("HTTP/1.1 404 Not Found\r\n"));

        let expected_cl = format!("content-length: {}\r\n", body.len());
        assert!(output_str.contains(&expected_cl));

        let sep_pos = output_str.find("\r\n\r\n").unwrap();
        assert_eq!(output_buffer.len(), sep_pos + 4);
        assert_eq!(written, output_buffer.len());
    }

    #[test]
    fn test_http1_process_handler_request_response() {
        struct EchoHandler;
        impl crate::http::handler::Handler for EchoHandler {
            fn handle(&self, mut req: Request<Box<dyn Read + '_>>) -> Response<Vec<u8>> {
                let remote = req.extensions().get::<SocketAddr>().copied();
                let mut body = String::new();
                req.body_mut().read_to_string(&mut body).unwrap();
                let resp_body = format!(
                    "{} {} {:?} {}",
                    req.method(),
                    req.uri().path(),
                    remote.is_some(),
                    body
                );
                Response::builder()
                    .status(StatusCode::CREATED)
                    .header(CONTENT_TYPE, HeaderValue::from_static("text/plain"))
                    .body(resp_body.into_bytes())
                    .unwrap()
            }
        }

        // Case 1: POST with body
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server_thread = std::thread::spawn(move || {
            let http1 = Http1::new(4096, EchoHandler);
            let (stream, client_addr) = listener.accept().unwrap();
            http1.process(&stream, &client_addr).unwrap()
        });

        let mut client = TcpStream::connect(addr).unwrap();
        client
            .write_all(b"POST /echo?k=v HTTP/1.1\r\nHost: localhost\r\nContent-Length: 5\r\n\r\nhello")
            .unwrap();
        client.shutdown(Shutdown::Write).unwrap();

        let mut raw_resp = Vec::new();
        client.read_to_end(&mut raw_resp).unwrap();
        let process_res = server_thread.join().unwrap();
        assert_eq!(process_res.written, raw_resp.len());

        let resp_str = String::from_utf8_lossy(&raw_resp);
        let (head, body) = resp_str.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 201 Created\r\n"));
        assert!(head.contains("server: httprs\r\n"));
        assert!(head.contains("connection: close\r\n"));
        assert!(head.contains("content-type: text/plain\r\n"));
        assert_eq!(body, "POST /echo true hello");

        // Case 2: HEAD suppresses body bytes
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server_thread = std::thread::spawn(move || {
            let http1 = Http1::new(4096, EchoHandler);
            let (stream, client_addr) = listener.accept().unwrap();
            http1.process(&stream, &client_addr).unwrap()
        });

        let mut client = TcpStream::connect(addr).unwrap();
        client
            .write_all(b"HEAD /head HTTP/1.0\r\nHost: localhost\r\n\r\n")
            .unwrap();
        client.shutdown(Shutdown::Write).unwrap();

        let mut raw_resp = Vec::new();
        client.read_to_end(&mut raw_resp).unwrap();
        let process_res = server_thread.join().unwrap();
        assert_eq!(process_res.written, raw_resp.len());

        let resp_str = String::from_utf8_lossy(&raw_resp);
        let (head, body) = resp_str.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.0 201 Created\r\n"));
        assert!(head.contains("server: httprs\r\n"));
        assert!(head.contains("connection: close\r\n"));
        assert!(head.contains("content-length: 16\r\n"));
        assert_eq!(body, "");
    }
}
