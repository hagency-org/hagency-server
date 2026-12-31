use tokio::io::{AsyncReadExt, AsyncWriteExt};

// Without a reqsign crypto backend every S3 media write fails before leaving the process.
#[tokio::test]
async fn s3_write_is_signed_and_sent() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buffer = [0; 4096];
        let read = socket.read(&mut buffer).await.unwrap();
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nETag: \"x\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        String::from_utf8_lossy(&buffer[..read]).to_lowercase()
    });
    let s3 = opendal::services::S3::default()
        .bucket("media")
        .region("us-east-1")
        .endpoint(&endpoint)
        .access_key_id("test")
        .secret_access_key("test");
    opendal::Operator::new(s3)
        .unwrap()
        .write("probe", "hello")
        .await
        .unwrap();
    assert!(server.await.unwrap().contains("authorization: aws4-hmac-sha256"));
}
