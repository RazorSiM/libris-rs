use crate::db::models::User;

pub fn can_manage_book(user: &User, created_by: i64) -> bool {
    user.is_admin() || user.id == created_by
}
