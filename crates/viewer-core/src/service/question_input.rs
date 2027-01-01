//! Only a verified pending callback on a live session can receive an answer.
use super::ViewerService;
use tokn_session_service::interaction::{
  SessionQuestionStatus, SessionQuestionStatusRequest, SubmitSessionInputResponse, SubmitSessionQuestionAnswersRequest,
};

impl ViewerService {
  pub async fn get_session_question_status(
    &self,
    request: SessionQuestionStatusRequest,
  ) -> Result<SessionQuestionStatus, String> {
    self.session_service().question_status(&request).await
  }

  pub async fn submit_session_question_answers(
    &self,
    request: SubmitSessionQuestionAnswersRequest,
  ) -> Result<SubmitSessionInputResponse, String> {
    self.session_service().answer_question(&request).await
  }
}
