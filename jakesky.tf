terraform {
  backend "s3" {
    bucket = "jluszcz-tf-state"
    key    = "jakesky"
    region = "us-east-2"
  }
}

# Sourced from environment variables named TF_VAR_${VAR_NAME}
variable "jakesky_api_key" {}

variable "jakesky_skill_id" {}

variable "jakesky_latitude" {}

variable "jakesky_longitude" {}

variable "aws_region" {
  type    = string
  default = "us-east-1"
}

provider "aws" {
  region = var.aws_region
}

module "lambda" {
  source = "git::https://github.com/jluszcz/lambda-utils.git?ref=v1.0.0"

  name              = "jakesky"
  description       = "Retrieve local weather for commutes and lunchtime"
  github_repository = "jluszcz/JakeSky-rs"
  timeout           = 10

  environment = {
    JAKESKY_API_KEY   = var.jakesky_api_key
    JAKESKY_LATITUDE  = var.jakesky_latitude
    JAKESKY_LONGITUDE = var.jakesky_longitude
  }
}

moved {
  from = aws_lambda_function.jakesky
  to   = module.lambda.aws_lambda_function.this
}

moved {
  from = aws_cloudwatch_log_group.jakesky_logs
  to   = module.lambda.aws_cloudwatch_log_group.this
}

moved {
  from = aws_iam_role.lambda
  to   = module.lambda.aws_iam_role.lambda
}

moved {
  from = aws_iam_role_policy_attachment.basic_execution_role_attachment
  to   = module.lambda.aws_iam_role_policy_attachment.basic_execution
}

moved {
  from = aws_iam_policy.github_deploy
  to   = module.lambda.aws_iam_policy.github_deploy
}

moved {
  from = aws_iam_role.github_deploy
  to   = module.lambda.aws_iam_role.github_deploy
}

moved {
  from = aws_iam_role_policy_attachment.github_deploy
  to   = module.lambda.aws_iam_role_policy_attachment.github_deploy
}

data "aws_iam_policy_document" "bedrock" {
  statement {
    actions = ["bedrock:InvokeModel"]
    # Cross-region inference profiles route through multiple regions, so the wildcard region is required.
    # Both the foundation model and inference profile ARNs are needed: the profile is what gets invoked,
    # and it in turn routes to the underlying foundation model.
    # These must match jluszcz_rust_utils::bedrock::DEFAULT_MODEL_ID (or BEDROCK_MODEL_ID, if set); a mismatch
    # surfaces only as AccessDenied, which ai.rs swallows into the event-name fallback.
    resources = [
      "arn:aws:bedrock:*::foundation-model/anthropic.claude-haiku-5-5",
      "arn:aws:bedrock:*:*:inference-profile/us.anthropic.claude-haiku-5-5",
    ]
  }
}

resource "aws_iam_policy" "bedrock" {
  name   = "jakesky.bedrock"
  policy = data.aws_iam_policy_document.bedrock.json
}

resource "aws_iam_role_policy_attachment" "bedrock" {
  role       = module.lambda.role_name
  policy_arn = aws_iam_policy.bedrock.arn
}

resource "aws_lambda_permission" "allow_alexa" {
  statement_id       = "AllowExecutionFromAlexa"
  action             = "lambda:InvokeFunction"
  function_name      = module.lambda.function_name
  principal          = "alexa-appkit.amazon.com"
  event_source_token = var.jakesky_skill_id
}
