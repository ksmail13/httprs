use flate2::read::GzDecoder;
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Cursor, Read, Write},
    net::{SocketAddr, TcpStream},
    time::{Duration, SystemTime},
};

use crate::{
    http::{
        handler::Handler,
        header::{HttpHeaderValue, connection, content_type, date, keep_alive, server},
        request::HttpRequest,
        response::{HeaderSetter, HttpResponse},
        value::{
            Error::{self, EOF},
            HttpMethod, HttpResponseCode, HttpVersion,
        },
    },
    server::{
        self,
        Error::{IoFail, ParseFail},
        acceptor::AcceptorData,
        tcp::{ConnectionLifetime, Process, ProcessResult},
    },
};

pub mod handler;
pub mod header;
pub mod request;
pub mod response;
pub mod value;

#[derive(Debug, Clone, Copy)]
pub(super) enum Connection {
    KeepAlive(Option<u32>, Duration),
    Close,
}

pub struct Http1<T: Handler> {
    max_header_length: usize,
    connection: Connection,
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
        data_opt: Option<AcceptorData>,
    ) -> Result<ProcessResult, server::Error> {
        if let Err(e) = stream.set_nonblocking(false) {
            log::warn!("accepted stream fail to set blocking {}", e);
        }

        let mut reader: Box<dyn Read> = Box::new(stream);
        let writer: Box<dyn Write> = Box::new(stream);

        let read_header_res = self.read_header(client_addr, &mut reader);
        if let Err(e) = read_header_res {
            if e == EOF {
                return Err(server::Error::EOF);
            }
            self.error_response_for_invalid_request(writer);
            return Err(IoFail(
                ConnectionLifetime::Onetime,
                format!("Read header failed: ({})", e),
            ));
        }
        let (header_readed, headers) = read_header_res.unwrap();

        let init_request_res =
            self.init_request(client_addr, &headers.lines, headers.remain, reader);
        if let Err(e) = init_request_res {
            self.error_response_for_invalid_request(writer);
            return Err(ParseFail(ConnectionLifetime::Onetime, e.to_string()));
        }

        let mut request = init_request_res.unwrap();
        let mut response = HttpResponse::from_request(&request, writer);
        response.set_header(server(HttpHeaderValue::Str("httprs")));

        self.handler.handle(&mut request, &mut response);

        let res_header_keepalive = response.header().get("Keep-Alive");
        let res_header_connect = response.header().get("Connection");

        let base_conn = if res_header_keepalive.is_none() && res_header_connect.is_none() {
            self.connection
        } else if matches!(
            res_header_connect.as_ref(),
            Some(c) if c.to_str().eq_ignore_ascii_case("close")
        ) {
            Connection::Close
        } else if let Some(v) = res_header_keepalive {
            let ka_value = v
                .to_str()
                .split_terminator(',')
                .filter_map(|e| e.trim().split_once('='))
                .map(|(k, v)| (k.trim(), v.trim()))
                .collect::<HashMap<&str, &str>>();
            let timeout = ka_value
                .get("timeout")
                .and_then(|v| v.parse::<u64>().ok())
                .map(Duration::from_secs);
            match timeout {
                Some(d) => {
                    let process_cnt = ka_value.get("max").and_then(|v| (*v).parse().ok());
                    Connection::KeepAlive(process_cnt, d)
                }
                None => {
                    log::warn!("Invalid keep-alive parameter {}", v.to_str());
                    self.connection
                }
            }
        } else if matches!(
            res_header_connect.as_ref(),
            Some(c) if c.to_str().eq_ignore_ascii_case("keep-alive")
        ) {
            self.connection
        } else {
            Connection::Close
        };

        let conn = match base_conn {
            Connection::Close => Connection::Close,
            Connection::KeepAlive(configured_max, d) => {
                let before_cnt = data_opt.map(|data| data as u32);
                let next_cnt = match (before_cnt, configured_max) {
                    (Some(prev), Some(max)) => Some(prev.saturating_sub(1).min(max)),
                    (Some(prev), None) => Some(prev.saturating_sub(1)),
                    (None, Some(max)) => Some(max),
                    (None, None) => None,
                };
                match next_cnt {
                    Some(0) => Connection::Close,
                    cnt_opt => Connection::KeepAlive(cnt_opt, d),
                }
            }
        };

        let lifetime = match conn {
            Connection::Close => {
                response.remove_header("Keep-Alive");
                response.set_header(connection(HttpHeaderValue::Str("close")));
                ConnectionLifetime::Onetime
            }
            Connection::KeepAlive(cnt_opt, d) => {
                response.set_header(connection(HttpHeaderValue::Str("keep-alive")));
                let ka_value = match cnt_opt {
                    Some(cnt) => format!("timeout={}, max={}", d.as_secs(), cnt),
                    None => format!("timeout={}", d.as_secs()),
                };
                response.set_header(keep_alive(HttpHeaderValue::String(ka_value)));

                ConnectionLifetime::Time(d, cnt_opt.map(|cnt| cnt as AcceptorData))
            }
        };

        response
            .flush()
            .map_err(|e| IoFail(ConnectionLifetime::Onetime, e.to_string()))?;

        Ok(ProcessResult {
            readed: header_readed,
            written: response.written(),
            lifetime,
        })
    }

    fn name(&self) -> String {
        return "http".to_string();
    }
}

impl<T> Http1<T>
where
    T: Handler,
{
    pub(super) fn new(max_header_length: usize, connection: Connection, handler: T) -> Self {
        return Http1 {
            max_header_length,
            connection,
            handler,
        };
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

            if readed == 0 {
                return Err(Error::EOF);
            }

            if readed > self.max_header_length {
                return Err(Error::BadRequest(
                    client_addr.clone(),
                    "header size limit exceed",
                ));
            }

            log::trace!("<< {}", buf);

            // head end
            if buf == "\r\n" {
                break;
            }

            if !buf.ends_with("\r\n") {
                return Err(Error::ParseFail(format!("Invalid header {}", buf)));
            }

            lines.push(buf);
        }

        let remain = Cursor::new(reader.buffer().to_vec());
        return Ok((readed, ReadHeaderResult { lines, remain }));
    }

    /**
     * Read header part of HTTP request
     */
    fn init_request<'a>(
        &self,
        client_addr: &'a std::net::SocketAddr,
        lines: &'a Vec<String>,
        remain: Cursor<Vec<u8>>,
        reader: Box<dyn Read + 'a>,
    ) -> Result<HttpRequest<'a>, Error> {
        let raw_header = &lines;
        let buf = raw_header[0].trim();

        let mut req_line = buf.split(" ");

        let method = req_line
            .next()
            .ok_or_else(|| Error::ParseFail(format!("invalid request line: {}", buf)))?;
        let path_query = req_line
            .next()
            .ok_or_else(|| Error::ParseFail(format!("invalid request line: {}", buf)))?;
        let version_str = req_line
            .next()
            .ok_or_else(|| Error::ParseFail(format!("invalid request line: {}", buf)))?;

        let version = HttpVersion::parse(version_str)
            .ok_or_else(|| Error::ParseFail(format!("invalid http version: {}", version_str)))?;

        let (path, param) = parse_url(path_query);

        let header = self.init_header(raw_header);
        let content_encoding = *header
            .get("Content-Encoding")
            .map_or(None, |v| v.first())
            .unwrap_or(&"");

        let body_reader = BodyReader { remain, reader };

        let body_reader: Box<dyn Read + 'a> = if content_encoding == "gzip" {
            Box::new(GzDecoder::new(body_reader))
        } else {
            Box::new(body_reader)
        };

        return Ok(HttpRequest::new(
            client_addr,
            HttpMethod::parse(method),
            version,
            path,
            header,
            param,
            body_reader,
        ));
    }

    fn init_header<'a>(&self, reader: &'a Vec<String>) -> HashMap<&'a str, Vec<&'a str>> {
        let mut header_map: HashMap<&str, Vec<&str>> = HashMap::new();
        for i in 1..reader.len() {
            let buf = reader[i].trim();

            let div_idx = match buf.find(':') {
                Some(idx) => idx,
                None => continue,
            };

            let (key, value) = buf.split_at(div_idx);

            put_data_to_hashmap(&mut header_map, key.trim(), value[1..].trim());
        }

        return header_map;
    }

    fn error_response_for_invalid_request<'a>(&self, stream: Box<dyn Write + 'a>) {
        let mut response = HttpResponse::new(HttpVersion::default(), stream);

        response.set_response_code(HttpResponseCode::BadRequest);
        response.set_header(server(HttpHeaderValue::Str("httprs")));
        response.set_header(content_type(HttpHeaderValue::Str("text/plain")));
        response.set_header(date(SystemTime::now()));
        let _ = response.write("Invalid request".as_bytes());
        let _ = response.flush();
    }
}

fn parse_url(query: &str) -> (String, HashMap<&str, Vec<&str>>) {
    let path_param: Vec<&str> = query.split("?").collect();

    if path_param.len() < 2 {
        return (path_param[0].to_string(), HashMap::new());
    }

    return (
        path_param[0].to_string(),
        path_param[1]
            .split("&")
            .filter(|p| !p.is_empty())
            .map(|s| match s.find('=') {
                Some(idx) => s.split_at(idx),
                None => (s, "=true"),
            })
            .fold(HashMap::new(), |mut m, p| {
                put_data_to_hashmap(&mut m, p.0, &p.1[1..]);
                return m;
            }),
    );
}

fn put_data_to_hashmap<'a>(map: &mut HashMap<&'a str, Vec<&'a str>>, key: &'a str, value: &'a str) {
    map.entry(key).or_default().push(value);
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

        return self.reader.read(buf);
    }
}

#[cfg(test)]
mod test {
    use std::{
        collections::HashMap,
        io::{Cursor, Read, Write},
        net::{Shutdown, SocketAddr, TcpListener, TcpStream},
        sync::{Mutex, mpsc},
        thread,
        time::Duration,
    };

    use nix::sys::signal::{SigSet, Signal};

    use crate::{
        Connection,
        http::{
            BodyReader, Http1,
            handler::Handler,
            header::{HttpHeaderValue, connection, keep_alive},
            parse_url,
            request::HttpRequest,
            response::{HeaderSetter, HttpResponse},
            value::Error,
        },
        server::tcp::{ConnectionLifetime, Process, TcpWorker, TcpWorkerContext},
        worker::Worker,
    };

    #[test]
    fn test_parse_url() {
        let (path, param) = parse_url("/test?asdf=asdf&asdf=fdsa");

        assert_eq!(path, "/test");
        assert_eq!(param.get("asdf"), Some(&vec!["asdf", "fdsa"]));
    }

    #[test]
    fn test_no_param() {
        let (path, param) = parse_url("/test");

        assert_eq!(path, "/test");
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
        fn handle(
            &self,
            _req: &mut crate::http::request::HttpRequest,
            _res: &mut crate::http::response::HttpResponse,
        ) {
        }
    }

    #[test]
    fn test_read_header() {
        use crate::http::Http1;
        use std::net::SocketAddr;

        let http1 = Http1::new(1024, Connection::Close, &DummyHandler);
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
        use crate::http::Http1;
        use std::net::SocketAddr;

        let http1 = Http1::new(10, Connection::Close, &DummyHandler);
        let client_addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();

        let header_data = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\nBody";
        let mut reader: Box<dyn std::io::Read> =
            Box::new(std::io::Cursor::new(header_data.to_vec()));

        let result = http1.read_header(&client_addr, &mut reader);
        assert!(result.is_err());
    }

    #[test]
    fn test_read_header_invalid_header_line() {
        use crate::http::Http1;
        use std::net::SocketAddr;

        let http1 = Http1::new(1024, Connection::Close, &DummyHandler);
        let client_addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();

        let header_data = b"GET / HTTP/1.1\r\nHost: localhost\n\nBody";
        let mut reader: Box<dyn std::io::Read> =
            Box::new(std::io::Cursor::new(header_data.to_vec()));

        let result = http1.read_header(&client_addr, &mut reader);
        assert!(result.is_err());
    }

    struct FnHandler<F>(F);
    fn make_handler<F>(f: F) -> FnHandler<F>
    where
        F: Fn(&mut HttpRequest, &mut HttpResponse),
    {
        FnHandler(f)
    }
    impl<F> Handler for FnHandler<F>
    where
        F: Fn(&mut HttpRequest, &mut HttpResponse),
    {
        fn handle(&self, req: &mut HttpRequest, res: &mut HttpResponse) {
            (self.0)(req, res);
        }
    }

    struct ParsedHttpResponse {
        status_line: String,
        headers: HashMap<String, String>,
        body: String,
    }

    fn create_tcp_pair() -> (TcpStream, TcpStream, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (server, client_addr) = listener.accept().unwrap();

        let timeout = Some(Duration::from_secs(2));
        client.set_read_timeout(timeout).unwrap();
        client.set_write_timeout(timeout).unwrap();
        server.set_read_timeout(timeout).unwrap();
        server.set_write_timeout(timeout).unwrap();

        (client, server, client_addr)
    }

    fn read_http_response(stream: &mut TcpStream) -> ParsedHttpResponse {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            stream.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
            if head.ends_with(b"\r\n\r\n") {
                break;
            }
        }

        let head_str = String::from_utf8(head).unwrap();
        let mut lines = head_str.split("\r\n").filter(|l| !l.is_empty());
        let status_line = lines.next().unwrap().to_string();

        let mut headers = HashMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }

        let content_len = headers
            .get("content-length")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        let mut body_buf = vec![0u8; content_len];
        if content_len > 0 {
            stream.read_exact(&mut body_buf).unwrap();
        }

        ParsedHttpResponse {
            status_line,
            headers,
            body: String::from_utf8(body_buf).unwrap(),
        }
    }

    #[test]
    fn test_read_header_eof() {
        let http1 = Http1::new(1024, Connection::Close, &DummyHandler);
        let client_addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let mut reader: Box<dyn Read> = Box::new(Cursor::new(Vec::<u8>::new()));

        let result = http1.read_header(&client_addr, &mut reader);
        assert!(matches!(result, Err(Error::EOF)));
    }

    #[test]
    fn test_process_default_connection_close() {
        let handler = make_handler(|_req, res| {
            let _ = res.write_all(b"closed");
        });
        let http1 = Http1::new(1024, Connection::Close, &handler);
        let (mut client, server, client_addr) = create_tcp_pair();

        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();

        let result = http1.process(&server, &client_addr, None).unwrap();
        assert_eq!(result.lifetime, ConnectionLifetime::Onetime);

        let resp = read_http_response(&mut client);
        assert_eq!(resp.status_line, "HTTP/1.1 200 OK");
        assert_eq!(
            resp.headers.get("connection").map(String::as_str),
            Some("close")
        );
        assert!(!resp.headers.contains_key("keep-alive"));
        assert_eq!(resp.body, "closed");
    }

    #[test]
    fn test_process_default_keepalive_headers_and_lifetime() {
        let handler = make_handler(|_req, res| {
            let _ = res.write_all(b"ok");
        });

        // Without max
        {
            let http1 = Http1::new(
                1024,
                Connection::KeepAlive(None, Duration::from_secs(15)),
                &handler,
            );
            let (mut client, server, client_addr) = create_tcp_pair();
            client
                .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();

            let result = http1.process(&server, &client_addr, None).unwrap();
            assert_eq!(
                result.lifetime,
                ConnectionLifetime::Time(Duration::from_secs(15), None)
            );

            let resp = read_http_response(&mut client);
            assert_eq!(
                resp.headers.get("connection").map(String::as_str),
                Some("keep-alive")
            );
            assert_eq!(
                resp.headers.get("keep-alive").map(String::as_str),
                Some("timeout=15")
            );
            assert_eq!(resp.body, "ok");
        }

        // With max
        {
            let http1 = Http1::new(
                1024,
                Connection::KeepAlive(Some(100), Duration::from_secs(30)),
                &handler,
            );
            let (mut client, server, client_addr) = create_tcp_pair();
            client
                .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();

            let result = http1.process(&server, &client_addr, None).unwrap();
            assert_eq!(
                result.lifetime,
                ConnectionLifetime::Time(Duration::from_secs(30), Some(100))
            );

            let resp = read_http_response(&mut client);
            assert_eq!(
                resp.headers.get("connection").map(String::as_str),
                Some("keep-alive")
            );
            assert_eq!(
                resp.headers.get("keep-alive").map(String::as_str),
                Some("timeout=30, max=100")
            );
            assert_eq!(resp.body, "ok");
        }
    }

    #[test]
    fn test_process_handler_override_keepalive_header() {
        let handler = make_handler(|_req, res| {
            res.set_header(keep_alive(HttpHeaderValue::Str("timeout=20, max=5")));
            let _ = res.write_all(b"custom");
        });
        let http1 = Http1::new(1024, Connection::Close, &handler);
        let (mut client, server, client_addr) = create_tcp_pair();

        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();

        let result = http1.process(&server, &client_addr, None).unwrap();
        assert_eq!(
            result.lifetime,
            ConnectionLifetime::Time(Duration::from_secs(20), Some(5))
        );

        let resp = read_http_response(&mut client);
        assert_eq!(
            resp.headers.get("connection").map(String::as_str),
            Some("keep-alive")
        );
        assert_eq!(
            resp.headers.get("keep-alive").map(String::as_str),
            Some("timeout=20, max=5")
        );
        assert_eq!(resp.body, "custom");
    }

    #[test]
    fn test_process_handler_invalid_keepalive_header_falls_back() {
        let handler = make_handler(|_req, res| {
            res.set_header(keep_alive(HttpHeaderValue::Str("invalid")));
            let _ = res.write_all(b"fallback");
        });
        let http1 = Http1::new(
            1024,
            Connection::KeepAlive(None, Duration::from_secs(12)),
            &handler,
        );
        let (mut client, server, client_addr) = create_tcp_pair();

        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();

        let result = http1.process(&server, &client_addr, None).unwrap();
        assert_eq!(
            result.lifetime,
            ConnectionLifetime::Time(Duration::from_secs(12), None)
        );

        let resp = read_http_response(&mut client);
        assert_eq!(
            resp.headers.get("connection").map(String::as_str),
            Some("keep-alive")
        );
        assert_eq!(
            resp.headers.get("keep-alive").map(String::as_str),
            Some("timeout=12")
        );
    }

    #[test]
    fn test_process_handler_override_connection_close() {
        let handler = make_handler(|_req, res| {
            res.set_header(connection(HttpHeaderValue::Str("close")));
            let _ = res.write_all(b"closing");
        });
        let http1 = Http1::new(
            1024,
            Connection::KeepAlive(Some(10), Duration::from_secs(30)),
            &handler,
        );
        let (mut client, server, client_addr) = create_tcp_pair();

        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();

        let result = http1.process(&server, &client_addr, None).unwrap();
        assert_eq!(result.lifetime, ConnectionLifetime::Onetime);

        let resp = read_http_response(&mut client);
        assert_eq!(
            resp.headers.get("connection").map(String::as_str),
            Some("close")
        );
        assert!(!resp.headers.contains_key("keep-alive"));
        assert_eq!(resp.body, "closing");
    }

    #[test]
    fn test_process_multiple_requests_and_eof_on_reused_stream() {
        let handler = make_handler(|req, res| {
            let len = req
                .header()
                .get("Content-Length")
                .and_then(|v| v.first())
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0);
            let mut body_buf = vec![0u8; len];
            if len > 0 {
                req.read_exact(&mut body_buf).unwrap();
            }
            let _ = write!(res, "{}:{}", req.path(), String::from_utf8_lossy(&body_buf));
        });

        let http1 = Http1::new(
            1024,
            Connection::KeepAlive(None, Duration::from_secs(10)),
            &handler,
        );
        let (mut client, server, client_addr) = create_tcp_pair();

        // Request 1
        client
            .write_all(b"GET /first HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let res1 = http1.process(&server, &client_addr, None).unwrap();
        assert_eq!(
            res1.lifetime,
            ConnectionLifetime::Time(Duration::from_secs(10), None)
        );
        let resp1 = read_http_response(&mut client);
        assert_eq!(resp1.body, "/first:");
        assert_eq!(
            resp1.headers.get("connection").map(String::as_str),
            Some("keep-alive")
        );

        // Request 2 on the same stream
        client
            .write_all(b"POST /second HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\n\r\nbody")
            .unwrap();
        let res2 = http1.process(&server, &client_addr, None).unwrap();
        assert_eq!(
            res2.lifetime,
            ConnectionLifetime::Time(Duration::from_secs(10), None)
        );
        let resp2 = read_http_response(&mut client);
        assert_eq!(resp2.body, "/second:body");
        assert_eq!(
            resp2.headers.get("connection").map(String::as_str),
            Some("keep-alive")
        );

        // Clean client shutdown -> EOF without spurious 400 Bad Request
        client.shutdown(Shutdown::Write).unwrap();
        let res3 = http1.process(&server, &client_addr, None);
        assert!(matches!(res3, Err(crate::server::Error::EOF)));
        drop(server);

        let mut eof_buf = [0u8; 1];
        assert_eq!(client.read(&mut eof_buf).unwrap(), 0);
    }

    static E2E_SIGNAL_LOCK: Mutex<()> = Mutex::new(());

    struct WorkerSignalGuard {
        #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
        worker_tid: nix::libc::pthread_t,
    }

    impl Drop for WorkerSignalGuard {
        fn drop(&mut self) {
            #[cfg(any(target_os = "linux"))]
            unsafe {
                nix::libc::pthread_kill(self.worker_tid, nix::libc::SIGURG);
            }
            #[cfg(any(target_os = "macos", target_os = "freebsd"))]
            {
                let _ = nix::sys::signal::kill(nix::unistd::getpid(), Signal::SIGURG);
            }
        }
    }

    #[test]
    fn test_http1_keepalive_end_to_end_with_tcp_worker() {
        let _lock = E2E_SIGNAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();

        let (tx, rx) = mpsc::channel();

        thread::scope(|s| {
            let handle = s.spawn(move || {
                let mut sigset = SigSet::empty();
                sigset.add(Signal::SIGURG);
                sigset.thread_block().unwrap();

                let tid = unsafe { nix::libc::pthread_self() };
                tx.send(tid).unwrap();

                let handler = make_handler(|req, res| {
                    if req.path() == "/close" {
                        res.set_header(connection(HttpHeaderValue::Str("close")));
                    }
                    let _ = write!(res, "path={}", req.path());
                });
                let http1 = Http1::new(
                    1024,
                    Connection::KeepAlive(None, Duration::from_secs(5)),
                    handler,
                );
                let worker = TcpWorker::new(
                    Duration::from_secs(2),
                    addr.to_string(),
                    &http1,
                    ConnectionLifetime::Time(Duration::from_secs(5), None),
                );
                let mut context = TcpWorkerContext { listener, sigset };
                worker.run(&mut context);
                worker.cleanup(&mut context);
            });

            let worker_tid = rx.recv().unwrap();
            let signal_guard = WorkerSignalGuard { worker_tid };

            let mut client = TcpStream::connect(addr).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();

            client
                .write_all(b"GET /1 HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let resp1 = read_http_response(&mut client);
            assert_eq!(resp1.status_line, "HTTP/1.1 200 OK");
            assert_eq!(
                resp1.headers.get("connection").map(String::as_str),
                Some("keep-alive")
            );
            assert_eq!(
                resp1.headers.get("keep-alive").map(String::as_str),
                Some("timeout=5")
            );
            assert_eq!(resp1.body, "path=/1");

            client
                .write_all(b"GET /2 HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let resp2 = read_http_response(&mut client);
            assert_eq!(resp2.status_line, "HTTP/1.1 200 OK");
            assert_eq!(
                resp2.headers.get("connection").map(String::as_str),
                Some("keep-alive")
            );
            assert_eq!(resp2.body, "path=/2");

            client
                .write_all(b"GET /close HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let resp3 = read_http_response(&mut client);
            assert_eq!(resp3.status_line, "HTTP/1.1 200 OK");
            assert_eq!(
                resp3.headers.get("connection").map(String::as_str),
                Some("close")
            );
            assert!(!resp3.headers.contains_key("keep-alive"));
            assert_eq!(resp3.body, "path=/close");

            let mut eof_buf = [0u8; 1];
            assert_eq!(client.read(&mut eof_buf).unwrap(), 0);

            drop(signal_guard);
            handle.join().unwrap();
        });
    }

    #[test]
    fn test_process_keepalive_handler_connection_header_branches() {
        // 1. Handler sets `Connection: Keep-Alive` (mixed case) without `Keep-Alive` header
        {
            let handler = make_handler(|_req, res| {
                res.set_header(connection(HttpHeaderValue::Str("Keep-Alive")));
                let _ = res.write_all(b"ka");
            });
            let http1 = Http1::new(
                1024,
                Connection::KeepAlive(None, Duration::from_secs(15)),
                &handler,
            );
            let (mut client, server, client_addr) = create_tcp_pair();
            client
                .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();

            let result = http1.process(&server, &client_addr, None).unwrap();
            assert_eq!(
                result.lifetime,
                ConnectionLifetime::Time(Duration::from_secs(15), None)
            );
            let resp = read_http_response(&mut client);
            assert_eq!(
                resp.headers.get("connection").map(String::as_str),
                Some("keep-alive")
            );
            assert_eq!(
                resp.headers.get("keep-alive").map(String::as_str),
                Some("timeout=15")
            );
        }

        // 2. Handler sets both `Connection: CLOSE` and `Keep-Alive: timeout=20, max=5` -> close wins
        {
            let handler = make_handler(|_req, res| {
                res.set_header(connection(HttpHeaderValue::Str("CLOSE")));
                res.set_header(keep_alive(HttpHeaderValue::Str("timeout=20, max=5")));
                let _ = res.write_all(b"close-wins");
            });
            let http1 = Http1::new(
                1024,
                Connection::KeepAlive(None, Duration::from_secs(15)),
                &handler,
            );
            let (mut client, server, client_addr) = create_tcp_pair();
            client
                .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();

            let result = http1.process(&server, &client_addr, None).unwrap();
            assert_eq!(result.lifetime, ConnectionLifetime::Onetime);
            let resp = read_http_response(&mut client);
            assert_eq!(
                resp.headers.get("connection").map(String::as_str),
                Some("close")
            );
        }

        // 3. Handler sets unknown `Connection: upgrade` without `Keep-Alive` header -> close
        {
            let handler = make_handler(|_req, res| {
                res.set_header(connection(HttpHeaderValue::Str("upgrade")));
                let _ = res.write_all(b"unknown");
            });
            let http1 = Http1::new(
                1024,
                Connection::KeepAlive(None, Duration::from_secs(15)),
                &handler,
            );
            let (mut client, server, client_addr) = create_tcp_pair();
            client
                .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();

            let result = http1.process(&server, &client_addr, None).unwrap();
            assert_eq!(result.lifetime, ConnectionLifetime::Onetime);
            let resp = read_http_response(&mut client);
            assert_eq!(
                resp.headers.get("connection").map(String::as_str),
                Some("close")
            );
        }

        // 4. Handler sets `Keep-Alive: max=5` (missing `timeout`) -> falls back to self.connection
        {
            let handler = make_handler(|_req, res| {
                res.set_header(keep_alive(HttpHeaderValue::Str("max=5")));
                let _ = res.write_all(b"missing-timeout");
            });
            let http1 = Http1::new(
                1024,
                Connection::KeepAlive(None, Duration::from_secs(12)),
                &handler,
            );
            let (mut client, server, client_addr) = create_tcp_pair();
            client
                .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();

            let result = http1.process(&server, &client_addr, None).unwrap();
            assert_eq!(
                result.lifetime,
                ConnectionLifetime::Time(Duration::from_secs(12), None)
            );
            let resp = read_http_response(&mut client);
            assert_eq!(
                resp.headers.get("connection").map(String::as_str),
                Some("keep-alive")
            );
            assert_eq!(
                resp.headers.get("keep-alive").map(String::as_str),
                Some("timeout=12")
            );
        }

        // 5. Handler sets `Keep-Alive: max=5, timeout=10` (reversed parameter order)
        {
            let handler = make_handler(|_req, res| {
                res.set_header(keep_alive(HttpHeaderValue::Str("max=5, timeout=10")));
                let _ = res.write_all(b"reversed");
            });
            let http1 = Http1::new(1024, Connection::Close, &handler);
            let (mut client, server, client_addr) = create_tcp_pair();
            client
                .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();

            let result = http1.process(&server, &client_addr, None).unwrap();
            assert_eq!(
                result.lifetime,
                ConnectionLifetime::Time(Duration::from_secs(10), Some(5))
            );
            let resp = read_http_response(&mut client);
            assert_eq!(
                resp.headers.get("connection").map(String::as_str),
                Some("keep-alive")
            );
            assert_eq!(
                resp.headers.get("keep-alive").map(String::as_str),
                Some("timeout=10, max=5")
            );
        }
    }

    #[test]
    fn test_process_keepalive_handler_max_decrements_and_closes() {
        let handler = make_handler(|req, res| {
            res.set_header(keep_alive(HttpHeaderValue::Str("max=3, timeout=10")));
            let _ = write!(res, "{}", req.path());
        });
        let http1 = Http1::new(1024, Connection::Close, &handler);
        let (mut client, server, client_addr) = create_tcp_pair();

        // Req 1: data_opt = None -> max=3
        client
            .write_all(b"GET /1 HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let res1 = http1.process(&server, &client_addr, None).unwrap();
        assert_eq!(
            res1.lifetime,
            ConnectionLifetime::Time(Duration::from_secs(10), Some(3))
        );
        let resp1 = read_http_response(&mut client);
        assert_eq!(
            resp1.headers.get("connection").map(String::as_str),
            Some("keep-alive")
        );
        assert_eq!(
            resp1.headers.get("keep-alive").map(String::as_str),
            Some("timeout=10, max=3")
        );

        // Req 2: data_opt = Some(3) -> max=2
        client
            .write_all(b"GET /2 HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let res2 = http1.process(&server, &client_addr, Some(3)).unwrap();
        assert_eq!(
            res2.lifetime,
            ConnectionLifetime::Time(Duration::from_secs(10), Some(2))
        );
        let resp2 = read_http_response(&mut client);
        assert_eq!(
            resp2.headers.get("connection").map(String::as_str),
            Some("keep-alive")
        );
        assert_eq!(
            resp2.headers.get("keep-alive").map(String::as_str),
            Some("timeout=10, max=2")
        );

        // Req 3: data_opt = Some(2) -> max=1
        client
            .write_all(b"GET /3 HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let res3 = http1.process(&server, &client_addr, Some(2)).unwrap();
        assert_eq!(
            res3.lifetime,
            ConnectionLifetime::Time(Duration::from_secs(10), Some(1))
        );
        let resp3 = read_http_response(&mut client);
        assert_eq!(
            resp3.headers.get("connection").map(String::as_str),
            Some("keep-alive")
        );
        assert_eq!(
            resp3.headers.get("keep-alive").map(String::as_str),
            Some("timeout=10, max=1")
        );

        // Req 4: data_opt = Some(1) -> Onetime, Connection: close
        client
            .write_all(b"GET /4 HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let res4 = http1.process(&server, &client_addr, Some(1)).unwrap();
        assert_eq!(res4.lifetime, ConnectionLifetime::Onetime);
        let resp4 = read_http_response(&mut client);
        assert_eq!(
            resp4.headers.get("connection").map(String::as_str),
            Some("close")
        );
    }

    #[test]
    fn test_process_default_keepalive_max_decrements_and_closes() {
        let handler = make_handler(|req, res| {
            let _ = write!(res, "{}", req.path());
        });
        let http1 = Http1::new(
            1024,
            Connection::KeepAlive(Some(2), Duration::from_secs(10)),
            &handler,
        );
        let (mut client, server, client_addr) = create_tcp_pair();

        // Req 1: data_opt = None -> max=2
        client
            .write_all(b"GET /1 HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let res1 = http1.process(&server, &client_addr, None).unwrap();
        assert_eq!(
            res1.lifetime,
            ConnectionLifetime::Time(Duration::from_secs(10), Some(2))
        );
        let resp1 = read_http_response(&mut client);
        assert_eq!(
            resp1.headers.get("keep-alive").map(String::as_str),
            Some("timeout=10, max=2")
        );

        // Req 2: data_opt = Some(2) -> max=1
        client
            .write_all(b"GET /2 HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let res2 = http1.process(&server, &client_addr, Some(2)).unwrap();
        assert_eq!(
            res2.lifetime,
            ConnectionLifetime::Time(Duration::from_secs(10), Some(1))
        );
        let resp2 = read_http_response(&mut client);
        assert_eq!(
            resp2.headers.get("keep-alive").map(String::as_str),
            Some("timeout=10, max=1")
        );

        // Req 3: data_opt = Some(1) -> Onetime, Connection: close
        client
            .write_all(b"GET /3 HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let res3 = http1.process(&server, &client_addr, Some(1)).unwrap();
        assert_eq!(res3.lifetime, ConnectionLifetime::Onetime);
        let resp3 = read_http_response(&mut client);
        assert_eq!(
            resp3.headers.get("connection").map(String::as_str),
            Some("close")
        );
    }

    #[test]
    fn test_process_keepalive_handler_timeout_only_with_prior_count() {
        let handler = make_handler(|req, res| {
            res.set_header(keep_alive(HttpHeaderValue::Str("timeout=10")));
            let _ = write!(res, "{}", req.path());
        });
        let http1 = Http1::new(1024, Connection::Close, &handler);
        let (mut client, server, client_addr) = create_tcp_pair();

        // data_opt = Some(3) -> decrements to 2
        client
            .write_all(b"GET /a HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let res1 = http1.process(&server, &client_addr, Some(3)).unwrap();
        assert_eq!(
            res1.lifetime,
            ConnectionLifetime::Time(Duration::from_secs(10), Some(2))
        );
        let resp1 = read_http_response(&mut client);
        assert_eq!(
            resp1.headers.get("keep-alive").map(String::as_str),
            Some("timeout=10, max=2")
        );

        // data_opt = Some(1) -> closes
        client
            .write_all(b"GET /b HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let res2 = http1.process(&server, &client_addr, Some(1)).unwrap();
        assert_eq!(res2.lifetime, ConnectionLifetime::Onetime);
        let resp2 = read_http_response(&mut client);
        assert_eq!(
            resp2.headers.get("connection").map(String::as_str),
            Some("close")
        );
    }

    #[test]
    fn test_process_keepalive_zero_max_closes_cleanly() {
        // 1. Handler sets `Keep-Alive: timeout=10, max=0` with data_opt = None -> closes immediately
        {
            let handler = make_handler(|_req, res| {
                res.set_header(keep_alive(HttpHeaderValue::Str("timeout=10, max=0")));
                let _ = res.write_all(b"zero-max");
            });
            let http1 = Http1::new(1024, Connection::Close, &handler);
            let (mut client, server, client_addr) = create_tcp_pair();

            client
                .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let res = http1.process(&server, &client_addr, None).unwrap();
            assert_eq!(res.lifetime, ConnectionLifetime::Onetime);
            let resp = read_http_response(&mut client);
            assert_eq!(
                resp.headers.get("connection").map(String::as_str),
                Some("close")
            );
        }

        // 2. Handler sets `Keep-Alive: timeout=10` with data_opt = Some(0) -> closes without underflow
        {
            let handler = make_handler(|_req, res| {
                res.set_header(keep_alive(HttpHeaderValue::Str("timeout=10")));
                let _ = res.write_all(b"zero-prior");
            });
            let http1 = Http1::new(1024, Connection::Close, &handler);
            let (mut client, server, client_addr) = create_tcp_pair();

            client
                .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let res = http1.process(&server, &client_addr, Some(0)).unwrap();
            assert_eq!(res.lifetime, ConnectionLifetime::Onetime);
            let resp = read_http_response(&mut client);
            assert_eq!(
                resp.headers.get("connection").map(String::as_str),
                Some("close")
            );
        }
    }

    #[test]
    fn test_http1_keepalive_max_end_to_end_with_tcp_worker() {
        let _lock = E2E_SIGNAL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();

        let (tx, rx) = mpsc::channel();

        thread::scope(|s| {
            let handle = s.spawn(move || {
                let mut sigset = SigSet::empty();
                sigset.add(Signal::SIGURG);
                sigset.thread_block().unwrap();

                let tid = unsafe { nix::libc::pthread_self() };
                tx.send(tid).unwrap();

                let handler = make_handler(|req, res| {
                    res.set_header(keep_alive(HttpHeaderValue::Str("max=3, timeout=5")));
                    let _ = write!(res, "path={}", req.path());
                });
                let http1 = Http1::new(1024, Connection::Close, handler);
                let worker = TcpWorker::new(
                    Duration::from_secs(2),
                    addr.to_string(),
                    &http1,
                    ConnectionLifetime::Time(Duration::from_secs(5), None),
                );
                let mut context = TcpWorkerContext { listener, sigset };
                worker.run(&mut context);
                worker.cleanup(&mut context);
            });

            let worker_tid = rx.recv().unwrap();
            let signal_guard = WorkerSignalGuard { worker_tid };

            let mut client = TcpStream::connect(addr).unwrap();
            client
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();

            // Request 1 -> max=3
            client
                .write_all(b"GET /1 HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let resp1 = read_http_response(&mut client);
            assert_eq!(
                resp1.headers.get("connection").map(String::as_str),
                Some("keep-alive")
            );
            assert_eq!(
                resp1.headers.get("keep-alive").map(String::as_str),
                Some("timeout=5, max=3")
            );

            // Request 2 -> max=2
            client
                .write_all(b"GET /2 HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let resp2 = read_http_response(&mut client);
            assert_eq!(
                resp2.headers.get("connection").map(String::as_str),
                Some("keep-alive")
            );
            assert_eq!(
                resp2.headers.get("keep-alive").map(String::as_str),
                Some("timeout=5, max=2")
            );

            // Request 3 -> max=1
            client
                .write_all(b"GET /3 HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let resp3 = read_http_response(&mut client);
            assert_eq!(
                resp3.headers.get("connection").map(String::as_str),
                Some("keep-alive")
            );
            assert_eq!(
                resp3.headers.get("keep-alive").map(String::as_str),
                Some("timeout=5, max=1")
            );

            // Request 4 -> connection: close and server closes socket
            client
                .write_all(b"GET /4 HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .unwrap();
            let resp4 = read_http_response(&mut client);
            assert_eq!(
                resp4.headers.get("connection").map(String::as_str),
                Some("close")
            );

            let mut eof_buf = [0u8; 1];
            assert_eq!(client.read(&mut eof_buf).unwrap(), 0);

            drop(signal_guard);
            handle.join().unwrap();
        });
    }
}
