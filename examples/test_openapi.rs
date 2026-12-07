use utoipa::OpenApi;

mod test_module {
    use utoipa::path;
    use uuid::Uuid;
    use serde::{Serialize, Deserialize};
    use utoipa::ToSchema;

    #[derive(Serialize, ToSchema, Debug)]
    pub struct Item {
        pub id: Uuid,
        pub name: String,
    }

    #[path(
        get,
        path = "/api/test/items",
        tag = "test",
        responses(
            (status = 200, description = "Items", body = Vec<Item>),
        )
    )]
    pub async fn list_items() -> Vec<Item> {
        vec![]
    }
}

#[derive(OpenApi)]
#[openapi(
    paths(test_module::list_items),
    components(schemas(test_module::Item))
)]
struct ApiDoc;

fn main() {
    let doc = ApiDoc::openapi();
    let json = doc.to_pretty_json().unwrap();
    println!("{}", json);
}
