use dashmap::DashMap;
use std::{env, fs, sync::Arc};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

type ResourceId = [u8; 16];
type ResourceBody = Vec<u8>;

#[derive(Clone)]
struct Database {
    storage: Arc<DashMap<ResourceId, ResourceBody>>,
}

impl Database {
    fn new() -> Self {
        Self {
            storage: Arc::new(DashMap::new()),
        }
    }

    fn get(&self, id: &ResourceId) -> Option<ResourceBody> {
        self.storage.get(id).map(|v| v.clone())
    }

    fn get_all(&self) -> Vec<(ResourceId, ResourceBody)> {
        self.storage
            .iter()
            .map(|entry| (*entry.key(), entry.value().clone()))
            .collect()
    }

    fn set(&self, id: ResourceId, body: ResourceBody) -> bool {
        let existed = self.storage.contains_key(&id);
        self.storage.insert(id, body);
        !existed
    }

    fn update(&self, id: &ResourceId, body: ResourceBody) -> bool {
        match self.storage.get_mut(id) {
            Some(mut entry) => {
                *entry = body;
                true
            }
            None => false,
        }
    }

    fn delete(&self, id: &ResourceId) -> bool {
        self.storage.remove(id).is_some()
    }

    fn delete_all(&self) {
        self.storage.clear();
    }
}

#[derive(Debug)]
enum Operation {
    Get = 1,
    GetAll = 2,
    Set = 3,
    Update = 4,
    Delete = 5,
    DeleteAll = 6,
}

impl Operation {
    fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Operation::Get),
            2 => Some(Operation::GetAll),
            3 => Some(Operation::Set),
            4 => Some(Operation::Update),
            5 => Some(Operation::Delete),
            6 => Some(Operation::DeleteAll),
            _ => None,
        }
    }
}

#[derive(Debug)]
enum StatusCode {
    Ok = 1,
    Created = 2,
    NotFound = 3,
    BadRequest = 4,
}

struct Message {
    operation: Operation,
    resource_id: Option<ResourceId>,
    resource_body: Option<ResourceBody>,
}

async fn read_message(
    stream: &mut UnixStream,
) -> Result<Message, Box<dyn std::error::Error + Send + Sync>> {
    let mut length_buf = [0u8; 4];
    stream.read_exact(&mut length_buf).await?;
    let content_length = u32::from_be_bytes(length_buf) as usize;

    let mut content_buf = vec![0u8; content_length];
    stream.read_exact(&mut content_buf).await?;

    if content_buf.is_empty() {
        return Err("Empty content".into());
    }

    let operation = Operation::from_u8(content_buf[0]).ok_or("Invalid operation")?;

    match operation {
        Operation::GetAll | Operation::DeleteAll => Ok(Message {
            operation,
            resource_id: None,
            resource_body: None,
        }),
        Operation::Get | Operation::Delete => {
            if content_buf.len() < 17 {
                return Err("Invalid message length for GET/DELETE".into());
            }
            let mut resource_id = [0u8; 16];
            resource_id.copy_from_slice(&content_buf[1..17]);
            Ok(Message {
                operation,
                resource_id: Some(resource_id),
                resource_body: None,
            })
        }
        Operation::Set | Operation::Update => {
            if content_buf.len() < 17 {
                return Err("Invalid message length for SET/UPDATE".into());
            }
            let mut resource_id = [0u8; 16];
            resource_id.copy_from_slice(&content_buf[1..17]);
            let resource_body = if content_buf.len() > 17 {
                Some(content_buf[17..].to_vec())
            } else {
                Some(Vec::new())
            };
            Ok(Message {
                operation,
                resource_id: Some(resource_id),
                resource_body,
            })
        }
    }
}

async fn write_response(
    stream: &mut UnixStream,
    status: StatusCode,
    payload: Option<&[u8]>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let payload_len = payload.map_or(0, |p| p.len());
    let content_length = 1 + payload_len;

    let length_bytes = (content_length as u32).to_be_bytes();
    stream.write_all(&length_bytes).await?;
    stream.write_u8(status as u8).await?;

    if let Some(data) = payload {
        stream.write_all(data).await?;
    }

    stream.flush().await?;
    Ok(())
}

async fn handle_client(mut stream: UnixStream, db: Database) {
    loop {
        let message = match read_message(&mut stream).await {
            Ok(msg) => msg,
            Err(_) => {
                let _ = write_response(&mut stream, StatusCode::BadRequest, None).await;
                break;
            }
        };

        let result = match message.operation {
            Operation::Get => {
                if let Some(resource_id) = message.resource_id {
                    match db.get(&resource_id) {
                        Some(body) => {
                            write_response(&mut stream, StatusCode::Ok, Some(&body)).await
                        }
                        None => write_response(&mut stream, StatusCode::NotFound, None).await,
                    }
                } else {
                    write_response(&mut stream, StatusCode::BadRequest, None).await
                }
            }
            Operation::GetAll => {
                let all_data = db.get_all();
                let mut payload = Vec::new();
                for (id, body) in all_data {
                    payload.extend_from_slice(&id);
                    let body_len = (body.len() as u32).to_be_bytes();
                    payload.extend_from_slice(&body_len);
                    payload.extend_from_slice(&body);
                }
                write_response(&mut stream, StatusCode::Ok, Some(&payload)).await
            }
            Operation::Set => {
                if let (Some(resource_id), Some(resource_body)) =
                    (message.resource_id, message.resource_body)
                {
                    let is_new = db.set(resource_id, resource_body);
                    let status = if is_new {
                        StatusCode::Created
                    } else {
                        StatusCode::Ok
                    };
                    write_response(&mut stream, status, None).await
                } else {
                    write_response(&mut stream, StatusCode::BadRequest, None).await
                }
            }
            Operation::Update => {
                if let (Some(resource_id), Some(resource_body)) =
                    (message.resource_id, message.resource_body)
                {
                    if db.update(&resource_id, resource_body) {
                        write_response(&mut stream, StatusCode::Ok, None).await
                    } else {
                        write_response(&mut stream, StatusCode::NotFound, None).await
                    }
                } else {
                    write_response(&mut stream, StatusCode::BadRequest, None).await
                }
            }
            Operation::Delete => {
                if let Some(resource_id) = message.resource_id {
                    if db.delete(&resource_id) {
                        write_response(&mut stream, StatusCode::Ok, None).await
                    } else {
                        write_response(&mut stream, StatusCode::NotFound, None).await
                    }
                } else {
                    write_response(&mut stream, StatusCode::BadRequest, None).await
                }
            }
            Operation::DeleteAll => {
                db.delete_all();
                write_response(&mut stream, StatusCode::Ok, None).await
            }
        };

        if result.is_err() {
            break;
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let socket_name = env::var("SOCKET_NAME").unwrap_or_else(|_| "beer_cache".to_string());
    let socket_path = format!("/tmp/{}.sock", socket_name);

    if fs::metadata(&socket_path).is_ok() {
        fs::remove_file(&socket_path)?;
    }

    let listener = UnixListener::bind(&socket_path)?;

    let mut perms = fs::metadata(&socket_path)?.permissions();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o666);
    }

    fs::set_permissions(&socket_path, perms)?;

    let db = Database::new();

    println!("🍺 Server listening on {}", socket_path);
    println!("Use 'SOCKET_NAME' environment variable to change the socket name.");

    loop {
        let (stream, _) = listener.accept().await?;
        let db_clone = db.clone();
        tokio::spawn(async move {
            handle_client(stream, db_clone).await;
        });
    }
}
