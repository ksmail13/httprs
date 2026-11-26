use std::io::Read;

use crate::http::{Request, Response};

pub trait Handler {
    fn handle(&self, req: Request<Box<dyn Read + '_>>) -> Response<Vec<u8>>;
}

impl<T: Handler> Handler for &T {
    fn handle(&self, req: Request<Box<dyn Read + '_>>) -> Response<Vec<u8>> {
        (**self).handle(req)
    }
}
